//! Pipeline orchestration, config persistence, and cache helpers for `optimus-gpui`.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rayon::prelude::*;

use optimus_agent::compiler::compile_extraction_logic_detailed;
use optimus_agent::{
    create_provider, discover_schema_from_spans, discover_schema_llm_with_config,
    load_compile_attempts, serialize_flat_graph, test_llm_connection, CompilationFailure,
    CompilationResult, CompileAttemptLog, CompileProgressEvent, CostTracker, LayoutManifest,
    LlmCallHistory, LlmCallRecord, LlmConnectionTest, OptimusConfig, SchemaDiscoveryOptions,
};
use optimus_core::{
    build_spatial_graph, extract_spans_with_quality_and_classification, generate_ascii_grid,
    generate_ascii_grid_with_config, GridConfig, GridFormat, PdfTypeResult, TextQualityReport,
    TextSpan,
};
use optimus_gpui::{pretty_json, DEFAULT_TEMPERATURE};
use optimus_router::{calculate_layout_id, is_layout_cached, is_valid_layout_id};
use optimus_runtime::{parse_extracted_with_confidence, WasmHost};

/// Runs an async future on the shared Tokio runtime used by `optimus-agent`.
pub fn block_on<F: Future>(future: F) -> F::Output {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime")
    })
    .block_on(future)
}

#[derive(Clone)]
pub struct CachedLayoutDetails {
    pub manifest: LayoutManifest,
    pub source_code: String,
    pub wasm_size_bytes: usize,
    pub compile_attempts: Vec<CompileAttemptLog>,
}

impl CachedLayoutDetails {
    /// Builds a [`CompileReport`] representing this cached layout's manifest and attempt logs.
    pub fn to_compile_report(&self) -> CompileReport {
        CompileReport {
            succeeded: true,
            model: self.manifest.model.clone(),
            size_bytes: self.wasm_size_bytes,
            compile_attempts: self.manifest.compile_attempts,
            extraction_attempts: self.manifest.extraction_attempts,
            llm_fix_count: self.manifest.llm_fix_count,
            cost_cents: self.manifest.token_usage.estimated_cost_cents,
            attempts: self.compile_attempts.clone(),
            error: None,
            last_stderr: String::new(),
        }
    }
}

#[derive(Clone)]
pub struct CompileReport {
    pub succeeded: bool,
    pub model: String,
    pub size_bytes: usize,
    pub compile_attempts: u32,
    pub extraction_attempts: u32,
    pub llm_fix_count: u32,
    pub cost_cents: u32,
    pub attempts: Vec<CompileAttemptLog>,
    pub error: Option<String>,
    pub last_stderr: String,
}

pub struct IngestOutcome {
    pub path: PathBuf,
    pub spans: Vec<TextSpan>,
    pub grid: String,
    pub flat_graph: String,
    pub layout_id: String,
    pub is_cached: bool,
    pub classification: PdfTypeResult,
    pub quality: TextQualityReport,
    pub cached_details: Option<CachedLayoutDetails>,
    pub preview_schema: String,
}

pub struct SchemaOutcome {
    pub schema: String,
    pub source_label: String,
    pub cost_cents: u32,
    pub input_tokens: usize,
    pub output_tokens: usize,
    pub temperature_used: Option<f32>,
    pub is_variant: bool,
}

pub struct CompileOutcome {
    pub source_code: String,
    pub report: CompileReport,
}

#[derive(Clone)]
pub struct CacheEntryInfo {
    pub id: String,
    pub schema: String,
    pub model: String,
    pub version: u32,
    pub wasm_bytes: usize,
}

pub struct BatchEntry {
    pub file: String,
    pub layout_id: String,
    pub success: bool,
    pub cached: bool,
    pub fields: usize,
    pub error: Option<String>,
    pub record: Option<serde_json::Value>,
    pub source_code: String,
    pub compile_report: Option<CompileReport>,
}

/// Reads cached manifest, generated Rust source, WASM byte size, and compile attempts for `layout_id`.
pub fn load_cached_layout_details(
    layout_id: &str,
    cache_dir: &Path,
) -> Option<CachedLayoutDetails> {
    if !is_valid_layout_id(layout_id) {
        return None;
    }
    let dir = cache_dir.join(layout_id);
    let manifest_json = std::fs::read_to_string(dir.join("manifest.json")).ok()?;
    let manifest: LayoutManifest = serde_json::from_str(&manifest_json).ok()?;
    let source_code = std::fs::read_to_string(dir.join("source.rs")).unwrap_or_default();
    let wasm_size_bytes = std::fs::metadata(cache_dir.join(format!("{layout_id}.wasm")))
        .map(|m| m.len() as usize)
        .unwrap_or(0);
    let compile_attempts = load_compile_attempts(layout_id, cache_dir);
    Some(CachedLayoutDetails {
        manifest,
        source_code,
        wasm_size_bytes,
        compile_attempts,
    })
}

pub fn ingest(
    path: PathBuf,
    cache_dir: &Path,
    config: &OptimusConfig,
) -> Result<IngestOutcome, String> {
    let (spans, quality, classification) = extract_spans_with_quality_and_classification(&path)
        .map_err(|e| format!("extract spans: {e}"))?;
    check_span_limit(&spans, config.core.max_spans)?;

    let graph = build_spatial_graph(&spans);
    let flat_graph = serialize_flat_graph(&graph);
    let layout_id = calculate_layout_id(&spans);
    let grid = document_grid(&spans, config);
    let cached_details = is_layout_cached(&layout_id, cache_dir)
        .then(|| load_cached_layout_details(&layout_id, cache_dir))
        .flatten()
        .filter(|details| details.manifest.cache_version == optimus_agent::CACHE_VERSION);
    let is_cached = cached_details.is_some();

    let preview_schema = if let Some(ref details) = cached_details {
        pretty_json(&details.manifest.schema).unwrap_or_else(|_| details.manifest.schema.clone())
    } else {
        let raw = discover_schema_from_spans(&spans);
        pretty_json(&raw).unwrap_or(raw)
    };

    Ok(IngestOutcome {
        path,
        spans,
        grid,
        flat_graph,
        layout_id,
        is_cached,
        classification,
        quality,
        cached_details,
        preview_schema,
    })
}

fn document_grid(spans: &[TextSpan], config: &OptimusConfig) -> String {
    generate_ascii_grid_with_config(
        spans,
        GridConfig {
            x_bucket: config.core.grid_x_bucket,
            y_bucket: config.core.grid_y_bucket,
            include_font_size: config.core.include_font_size,
        },
        GridFormat::Ascii,
    )
}

/// Interactive schema inference: surfaces LLM errors directly when an LLM
/// provider is enabled, and only falls back automatically when offline.
pub fn infer_schema(
    spans: &[TextSpan],
    grid: &str,
    custom_prompt: Option<&str>,
    config: &OptimusConfig,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<SchemaOutcome, String> {
    infer_schema_with_options(
        spans,
        grid,
        custom_prompt,
        None,
        false,
        0,
        config,
        history,
        event_tx,
    )
}

/// Interactive schema inference supporting alternative-schema exploration and variation nonces.
#[allow(clippy::too_many_arguments)]
pub fn infer_schema_with_options(
    spans: &[TextSpan],
    grid: &str,
    custom_prompt: Option<&str>,
    previous_schema: Option<&str>,
    explore_alternative: bool,
    variation_nonce: u64,
    config: &OptimusConfig,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<SchemaOutcome, String> {
    if spans.is_empty() {
        return Err("No spans loaded: open a PDF first".into());
    }
    if let Some(provider) = create_provider(&config.llm) {
        let grid = if grid.is_empty() {
            generate_ascii_grid(spans)
        } else {
            grid.to_string()
        };
        let prompt = custom_prompt.map(str::trim).filter(|s| !s.is_empty());
        let previous = previous_schema.map(str::trim).filter(|s| !s.is_empty());
        let base_temp = if config.llm.temperature.is_finite() {
            Some(config.llm.temperature.clamp(0.0, 2.0))
        } else {
            None
        };
        let temperature_used = if explore_alternative {
            Some(base_temp.unwrap_or(DEFAULT_TEMPERATURE).max(0.75))
        } else {
            base_temp
        };
        let options = SchemaDiscoveryOptions {
            custom_prompt: prompt,
            temperature: base_temp,
            previous_schema: previous,
            explore_alternative,
            variation_nonce: explore_alternative.then_some(variation_nonce),
        };
        let (raw_schema, usage) = block_on(discover_schema_llm_with_config(
            &grid,
            Some(provider.as_ref()),
            options,
            history,
            event_tx,
        ))
        .map_err(|e| format!("{e}"))?;

        let schema = pretty_json(&raw_schema).unwrap_or(raw_schema);
        return Ok(SchemaOutcome {
            schema,
            source_label: format!("LLM · {}", provider.model_name()),
            cost_cents: usage.estimated_cost_cents,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            temperature_used,
            is_variant: explore_alternative,
        });
    }

    if explore_alternative {
        return Err(
            "Alternative schema variants require an enabled LLM provider with an API key".into(),
        );
    }

    let raw = discover_schema_from_spans(spans);
    Ok(SchemaOutcome {
        schema: pretty_json(&raw).unwrap_or(raw),
        source_label: "Heuristic".into(),
        cost_cents: 0,
        input_tokens: 0,
        output_tokens: 0,
        temperature_used: None,
        is_variant: false,
    })
}

/// Tests LLM connectivity and basic completion using the provided configuration.
pub fn test_connection(config: &OptimusConfig) -> Result<LlmConnectionTest, String> {
    block_on(test_llm_connection(&config.llm)).map_err(|e| format!("{e}"))
}

fn infer_schema_for_batch(
    spans: &[TextSpan],
    grid: &str,
    custom_prompt: Option<&str>,
    config: &OptimusConfig,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<SchemaOutcome, String> {
    match infer_schema(spans, grid, custom_prompt, config, history, event_tx) {
        Ok(outcome) => Ok(outcome),
        Err(_) if !spans.is_empty() => {
            let raw = discover_schema_from_spans(spans);
            Ok(SchemaOutcome {
                schema: pretty_json(&raw).unwrap_or(raw),
                source_label: "Heuristic".into(),
                cost_cents: 0,
                input_tokens: 0,
                output_tokens: 0,
                temperature_used: None,
                is_variant: false,
            })
        }
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn compile(
    spans: &[TextSpan],
    flat_graph: &str,
    layout_id: &str,
    schema: &str,
    cache_dir: &Path,
    config: &OptimusConfig,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
    progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<CompileProgressEvent>>,
) -> CompileOutcome {
    let graph = build_spatial_graph(spans);
    let provider = create_provider(&config.llm);
    let configured_model = provider
        .as_ref()
        .map(|p| p.model_name().to_string())
        .unwrap_or_else(|| "offline".into());
    let mut tracker = CostTracker::default();

    let result = block_on(compile_extraction_logic_detailed(
        layout_id,
        &graph,
        Some(flat_graph),
        schema,
        cache_dir,
        &config.compilation,
        provider.as_deref(),
        &mut tracker,
        history,
        event_tx,
        progress_tx,
    ));

    let cost_cents = tracker
        .per_layout
        .get(layout_id)
        .map(|u| u.estimated_cost_cents)
        .unwrap_or(0);

    match result {
        Ok(CompilationResult {
            wasm_bytes,
            source_code,
            manifest,
            attempts,
        }) => CompileOutcome {
            source_code,
            report: CompileReport {
                succeeded: true,
                model: manifest.model,
                size_bytes: wasm_bytes.len(),
                compile_attempts: manifest.compile_attempts,
                extraction_attempts: manifest.extraction_attempts,
                llm_fix_count: manifest.llm_fix_count,
                cost_cents,
                attempts,
                error: None,
                last_stderr: String::new(),
            },
        },
        Err(CompilationFailure {
            error,
            last_source_code,
            last_stderr,
            attempts,
        }) => {
            let compile_attempts = attempts
                .iter()
                .filter(|a| a.phase.contains("compile"))
                .count() as u32;
            let extraction_attempts = attempts
                .iter()
                .filter(|a| a.phase.contains("extract") || a.phase.contains("validat"))
                .count() as u32;
            let llm_fix_count = attempts.iter().filter(|a| a.phase.contains("fix")).count() as u32;
            CompileOutcome {
                source_code: last_source_code,
                report: CompileReport {
                    succeeded: false,
                    model: configured_model,
                    size_bytes: 0,
                    compile_attempts,
                    extraction_attempts,
                    llm_fix_count,
                    cost_cents,
                    attempts,
                    error: Some(error),
                    last_stderr,
                },
            }
        }
    }
}

pub fn extract(
    layout_id: &str,
    cache_dir: &Path,
    host: &WasmHost,
    flat_graph: &str,
    expected_schema: Option<&str>,
    spans: Option<&[TextSpan]>,
) -> Result<serde_json::Value, String> {
    if !is_valid_layout_id(layout_id) {
        return Err(format!("invalid layout id: {layout_id:?}"));
    }
    let wasm_path = cache_dir.join(format!("{layout_id}.wasm"));
    let wasm =
        std::fs::read(&wasm_path).map_err(|e| format!("read {}: {e}", wasm_path.display()))?;
    let manifest = optimus_agent::read_bound_manifest(layout_id, cache_dir, &wasm)
        .map_err(|e| e.to_string())?;
    if expected_schema.is_some_and(|schema| !optimus_agent::schemas_match(schema, &manifest.schema))
    {
        return Err(
            "The cached extractor uses a different schema. Compile the current schema first."
                .into(),
        );
    }
    // Tier-1 declarative fast path: only used when the plan was verified for
    // exact parity against this manifest's WASM bytes at compile time.
    if let Some(spans) = spans.filter(|spans| !spans.is_empty()) {
        if let Some(plan) =
            optimus_agent::load_verified_plan(layout_id, cache_dir, &manifest.schema, &wasm)
        {
            let graph = build_spatial_graph(spans);
            let obj: serde_json::Map<String, serde_json::Value> =
                plan.evaluate_spatial(&graph).into_iter().collect();
            return Ok(serde_json::Value::Object(obj));
        }
    }
    // `layout_id` is content-invariant: documents sharing a template share an id
    // but not their span values. Always drive the module with the current
    // document's graph, falling back to the manifest only when the caller has
    // no document loaded.
    let graph = if flat_graph.trim().is_empty() {
        manifest.flat_graph.as_str()
    } else {
        flat_graph
    };
    let output = host
        .execute_extraction(layout_id, &wasm, graph)
        .map_err(|e| format!("execute: {e}"))?;
    let (record, confidence) =
        parse_extracted_with_confidence(&output).map_err(|e| format!("parse output: {e}"))?;

    let mut obj = serde_json::Map::new();
    for (key, value) in record.fields {
        obj.insert(key, value);
    }
    if !confidence.is_empty() {
        obj.insert(
            "_confidence".into(),
            serde_json::to_value(confidence).unwrap_or(serde_json::Value::Null),
        );
    }
    Ok(serde_json::Value::Object(obj))
}

struct PendingBatchFile {
    file: String,
    layout_id: String,
    spans: Vec<TextSpan>,
    flat_graph: String,
}

fn batch_entry(
    file: String,
    layout_id: String,
    result: Result<serde_json::Value, String>,
) -> BatchEntry {
    let (record, error) = match result {
        Ok(record) => (Some(record), None),
        Err(error) => (None, Some(error)),
    };
    BatchEntry {
        file,
        layout_id,
        success: record.is_some(),
        cached: false,
        fields: record
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .map_or(0, |fields| {
                fields.keys().filter(|key| *key != "_confidence").count()
            }),
        error,
        record,
        source_code: String::new(),
        compile_report: None,
    }
}

fn cached_batch_entry(
    file: String,
    layout_id: String,
    record: serde_json::Value,
    cache_dir: &Path,
) -> BatchEntry {
    let mut entry = batch_entry(file, layout_id, Ok(record));
    entry.cached = true;
    if let Some(details) = load_cached_layout_details(&entry.layout_id, cache_dir) {
        entry.compile_report = Some(details.to_compile_report());
        entry.source_code = details.source_code;
    }
    entry
}

#[allow(clippy::too_many_arguments)]
pub fn run_batch(
    paths: Vec<PathBuf>,
    cache_dir: &Path,
    config: &OptimusConfig,
    custom_prompt: Option<&str>,
    host: &WasmHost,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Vec<BatchEntry> {
    let mut results = Vec::with_capacity(paths.len());
    // Bound how many prepared documents can wait for cold onboarding.
    for chunk in paths.chunks(rayon::current_num_threads().clamp(1, 32)) {
        let prepared: Vec<_> = chunk
            .par_iter()
            .map(|path| {
                let file = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let spans = match batch_spans(path, config.core.max_spans) {
                    Ok(spans) => spans,
                    Err(error) => return Ok(batch_entry(file, String::new(), Err(error))),
                };
                let layout_id = calculate_layout_id(&spans);
                let flat_graph = serialize_flat_graph(&build_spatial_graph(&spans));
                match extract(&layout_id, cache_dir, host, &flat_graph, None, Some(&spans)) {
                    Ok(record) => Ok(cached_batch_entry(file, layout_id, record, cache_dir)),
                    Err(_) => Err(PendingBatchFile {
                        file,
                        layout_id,
                        spans,
                        flat_graph,
                    }),
                }
            })
            .collect();

        // Keep onboarding in input order so the same sample wins for a layout.
        // The cache recheck lets later files reuse an extractor built in this chunk.
        for item in prepared {
            let PendingBatchFile {
                file,
                layout_id,
                spans,
                flat_graph,
            } = match item {
                Ok(entry) => {
                    results.push(entry);
                    continue;
                }
                Err(pending) => pending,
            };
            if let Ok(record) =
                extract(&layout_id, cache_dir, host, &flat_graph, None, Some(&spans))
            {
                results.push(cached_batch_entry(file, layout_id, record, cache_dir));
                continue;
            }
            let grid = document_grid(&spans, config);
            let schema = match infer_schema_for_batch(
                &spans,
                &grid,
                custom_prompt,
                config,
                history,
                event_tx,
            ) {
                Ok(schema) => schema,
                Err(error) => {
                    results.push(batch_entry(file, layout_id, Err(error)));
                    continue;
                }
            };
            let compiled = compile(
                &spans,
                &flat_graph,
                &layout_id,
                &schema.schema,
                cache_dir,
                config,
                history,
                event_tx,
                None,
            );
            let result = match &compiled.report.error {
                Some(error) => Err(error.clone()),
                None => extract(
                    &layout_id,
                    cache_dir,
                    host,
                    &flat_graph,
                    Some(&schema.schema),
                    Some(&spans),
                ),
            };
            let mut entry = batch_entry(file, layout_id, result);
            entry.source_code = compiled.source_code;
            entry.compile_report = Some(compiled.report);
            results.push(entry);
        }
    }
    results
}

fn batch_spans(path: &Path, max_spans: usize) -> Result<Vec<TextSpan>, String> {
    let spans = optimus_core::extract_spans(path).map_err(|e| format!("extract spans: {e}"))?;
    check_span_limit(&spans, max_spans)?;
    Ok(spans)
}

fn check_span_limit(spans: &[TextSpan], max_spans: usize) -> Result<(), String> {
    if spans.len() > max_spans {
        return Err(format!(
            "Document has {} text spans and exceeds the configured limit of {max_spans}. Increase core.max_spans to extract the full document.",
            spans.len()
        ));
    }
    Ok(())
}

pub fn provider_summary(config: &OptimusConfig) -> String {
    if config.llm.provider_enabled {
        format!("{} · {}", config.llm.model, config.llm.base_url)
    } else {
        "offline (heuristic + template)".into()
    }
}

pub fn recent_files_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("recent.json")
}

/// Loads the recent-document list, dropping entries whose file no longer exists.
pub fn load_recent(cache_dir: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(recent_files_path(cache_dir))
        .ok()
        .and_then(|json| serde_json::from_str::<Vec<String>>(&json).ok())
        .map(|items| {
            items
                .into_iter()
                .map(PathBuf::from)
                .filter(|path| path.is_file())
                .take(10)
                .collect()
        })
        .unwrap_or_default()
}

/// Loads `optimus.toml` with environment overrides applied (before `{cache_dir}/config.json`).
pub fn load_base_config() -> OptimusConfig {
    let file = dirs::config_dir()
        .map(|dir| dir.join("Optimus").join("optimus.toml"))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("optimus.toml"));
    OptimusConfig::from_file(&file)
}

/// Loads `optimus.toml` (env overrides applied) and then `{cache_dir}/config.json`.
pub fn load_config(cache_dir: &Path) -> OptimusConfig {
    let mut config = load_base_config();
    let saved = cache_dir.join("config.json");
    if let Ok(json) = std::fs::read_to_string(&saved) {
        if let Ok(saved) = serde_json::from_str::<serde_json::Value>(&json) {
            if let Some(key) = saved
                .get("api_key")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                config.llm.api_key = Some(key.into());
                config.llm.provider_enabled = true;
            }
            if let Some(base_url) = saved
                .get("base_url")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                config.llm.base_url = base_url.into();
            }
            if let Some(model) = saved
                .get("model")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                config.llm.model = model.into();
            }
            if let Some(tokens) = saved.get("max_tokens").and_then(|v| v.as_u64()) {
                config.llm.max_tokens_per_call = (tokens as u32).clamp(1, 16384);
            }
            if let Some(temp) = saved.get("temperature").and_then(|v| v.as_f64()) {
                let temp = temp as f32;
                if temp.is_finite() {
                    config.llm.temperature = temp.clamp(0.0, 2.0);
                }
            }
        }
    }
    config
}

/// Collects cached layouts from `{cache_dir}/*.wasm` and `{cache_dir}/*/manifest.json`.
pub fn collect_cache_entries(cache_dir: &Path) -> Vec<CacheEntryInfo> {
    let mut ids = BTreeSet::new();
    if let Ok(read_dir) = std::fs::read_dir(cache_dir) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(id) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|name| name.strip_suffix(".wasm"))
                {
                    if is_valid_layout_id(id) {
                        ids.insert(id.to_string());
                    }
                }
            } else if path.is_dir() && path.join("manifest.json").is_file() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if is_valid_layout_id(name) {
                        ids.insert(name.to_string());
                    }
                }
            }
        }
    }

    ids.into_iter()
        .map(|id| {
            let manifest_path = cache_dir.join(&id).join("manifest.json");
            let manifest = std::fs::read_to_string(&manifest_path)
                .ok()
                .and_then(|json| serde_json::from_str::<LayoutManifest>(&json).ok());
            let wasm_bytes = std::fs::metadata(cache_dir.join(format!("{id}.wasm")))
                .map(|m| m.len() as usize)
                .unwrap_or(0);
            CacheEntryInfo {
                id,
                schema: manifest
                    .as_ref()
                    .map(|m| m.schema.clone())
                    .unwrap_or_else(|| "?".into()),
                model: manifest
                    .as_ref()
                    .map(|m| m.model.clone())
                    .unwrap_or_else(|| "?".into()),
                version: manifest.as_ref().map(|m| m.cache_version).unwrap_or(0),
                wasm_bytes,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    use optimus_agent::TokenUsage;

    /// A wasm module consisting of just the magic number and version.
    const WASM_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    /// Unique scratch cache directory that removes itself on drop.
    struct TempCacheDir {
        path: PathBuf,
    }

    impl TempCacheDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock is after the UNIX epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "optimus_gpui_cache_test_{label}_{}_{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp cache dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempCacheDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Serializes a fully populated [`LayoutManifest`] for `layout_id`.
    fn manifest_json(layout_id: &str, schema: &str, model: &str) -> String {
        let manifest = LayoutManifest {
            layout_id: layout_id.to_string(),
            schema: schema.to_string(),
            flat_graph: r#"{"nodes":[],"edges":[]}"#.to_string(),
            model: model.to_string(),
            compile_attempts: 1,
            extraction_attempts: 1,
            llm_fix_count: 0,
            token_usage: TokenUsage::default(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            cache_version: optimus_agent::CACHE_VERSION,
        };
        serde_json::to_string(&manifest).expect("serialize manifest")
    }

    #[test]
    fn collect_cache_entries_unions_wasm_files_and_manifest_dirs() {
        let dir = TempCacheDir::new("union");
        let cache_dir = dir.path();

        let id_a = "a".repeat(64);
        let id_b = "b".repeat(64);
        let id_c = "c".repeat(64);
        let id_d = "d".repeat(64);
        let id_e = "e".repeat(64);

        // (1) `{id_a}.wasm` only: no manifest directory.
        std::fs::write(cache_dir.join(format!("{id_a}.wasm")), WASM_HEADER)
            .expect("write wasm-only module");

        // (2) `{id_b}/manifest.json` only: no module.
        let dir_b = cache_dir.join(&id_b);
        std::fs::create_dir_all(&dir_b).expect("create manifest-only dir");
        std::fs::write(
            dir_b.join("manifest.json"),
            manifest_json(&id_b, r#"{"vendor":"string"}"#, "manifest-only-model"),
        )
        .expect("write manifest-only manifest");

        // (3) `{id_c}` with both sources: must be deduped into one entry.
        let dir_c = cache_dir.join(&id_c);
        std::fs::create_dir_all(&dir_c).expect("create combined dir");
        std::fs::write(
            dir_c.join("manifest.json"),
            manifest_json(&id_c, r#"{"total":"string"}"#, "combined-model"),
        )
        .expect("write combined manifest");
        std::fs::write(cache_dir.join(format!("{id_c}.wasm")), WASM_HEADER)
            .expect("write combined module");

        // (4) non-canonical file name: not a layout id, must be ignored.
        std::fs::write(cache_dir.join("not-an-id.wasm"), WASM_HEADER)
            .expect("write non-canonical module");

        // (5) directory named like a module: not a file, must be ignored.
        std::fs::create_dir_all(cache_dir.join(format!("{id_d}.wasm")))
            .expect("create directory named like a module");

        // (6) canonical-id directory without a manifest: no entry.
        std::fs::create_dir_all(cache_dir.join(&id_e)).expect("create manifest-less dir");

        // (7) non-canonical directory that does contain a manifest: no entry.
        let dir_bad = cache_dir.join("not-a-layout");
        std::fs::create_dir_all(&dir_bad).expect("create non-canonical manifest dir");
        std::fs::write(
            dir_bad.join("manifest.json"),
            manifest_json("not-a-layout", r#"{"ignored":"string"}"#, "ignored-model"),
        )
        .expect("write non-canonical manifest");

        let entries = collect_cache_entries(cache_dir);

        let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(
            ids,
            [id_a.as_str(), id_b.as_str(), id_c.as_str()],
            "only canonical ids from either source are listed, in sorted order"
        );
        assert_eq!(
            entries.iter().filter(|entry| entry.id == id_c).count(),
            1,
            "id_c is listed once even though it has both a module and a manifest"
        );

        let entry_a = entries
            .iter()
            .find(|entry| entry.id == id_a)
            .expect("id_a has an entry");
        assert_eq!(entry_a.wasm_bytes, WASM_HEADER.len());
        assert_eq!(entry_a.schema, "?");
        assert_eq!(entry_a.model, "?");
        assert_eq!(entry_a.version, 0);

        let entry_b = entries
            .iter()
            .find(|entry| entry.id == id_b)
            .expect("id_b has an entry");
        assert_eq!(entry_b.wasm_bytes, 0);
        assert_eq!(entry_b.schema, r#"{"vendor":"string"}"#);
        assert_eq!(entry_b.model, "manifest-only-model");
        assert_eq!(entry_b.version, optimus_agent::CACHE_VERSION);

        let entry_c = entries
            .iter()
            .find(|entry| entry.id == id_c)
            .expect("id_c has an entry");
        assert_eq!(entry_c.wasm_bytes, WASM_HEADER.len());
        assert_eq!(entry_c.schema, r#"{"total":"string"}"#);
        assert_eq!(entry_c.model, "combined-model");
        assert_eq!(entry_c.version, optimus_agent::CACHE_VERSION);

        assert!(
            !entries.iter().any(|entry| entry.id == "not-an-id"),
            "non-canonical file names are never listed"
        );
        assert!(
            !entries.iter().any(|entry| entry.id == id_d),
            "directories named like modules are never listed"
        );
        assert!(
            !entries.iter().any(|entry| entry.id == id_e),
            "canonical-id directories without a manifest.json are never listed"
        );
        assert!(
            !entries.iter().any(|entry| entry.id == "not-a-layout"),
            "non-canonical directory names are never listed, even with a manifest.json"
        );
    }

    #[test]
    fn collect_cache_entries_falls_back_when_manifest_is_unparsable() {
        let dir = TempCacheDir::new("bad-manifest");
        let id = "e".repeat(64);
        let layout_dir = dir.path().join(&id);
        std::fs::create_dir_all(&layout_dir).expect("create layout dir");
        std::fs::write(layout_dir.join("manifest.json"), "{ not valid json")
            .expect("write unparsable manifest");

        let entries = collect_cache_entries(dir.path());

        assert_eq!(entries.len(), 1, "the directory is still discoverable");
        let entry = &entries[0];
        assert_eq!(entry.id, id);
        assert_eq!(entry.schema, "?");
        assert_eq!(entry.model, "?");
        assert_eq!(entry.version, 0);
        assert_eq!(entry.wasm_bytes, 0);
    }

    #[test]
    fn collect_cache_entries_returns_empty_for_missing_directory() {
        let dir = TempCacheDir::new("missing");
        let missing = dir.path().join("does-not-exist");

        assert!(collect_cache_entries(&missing).is_empty());
        assert!(
            !missing.exists(),
            "collect_cache_entries must not create the cache dir"
        );
    }

    /// A manifest whose `wasm_blake3` describes different bytes than the cached
    /// module must be rejected before the module is executed; `run_batch` then
    /// falls back to a compile. No real module is needed: the guard fires before
    /// `execute_extraction`.
    #[test]
    fn extract_rejects_manifest_wasm_mismatch() {
        let dir = TempCacheDir::new("manifest-mismatch");
        let id = "a".repeat(64);
        let layout_dir = dir.path().join(&id);
        std::fs::create_dir_all(&layout_dir).expect("create layout dir");

        let mut manifest: serde_json::Value =
            serde_json::from_str(&manifest_json(&id, "{}", "m")).expect("parse test manifest");
        manifest["wasm_blake3"] = serde_json::json!("0".repeat(64));
        std::fs::write(
            layout_dir.join("manifest.json"),
            serde_json::to_string(&manifest).expect("serialize tampered manifest"),
        )
        .expect("write tampered manifest");
        std::fs::write(dir.path().join(format!("{id}.wasm")), WASM_HEADER)
            .expect("write cached module");

        let err = extract(&id, dir.path(), &WasmHost::new(), "g", None, None)
            .expect_err("a mismatched manifest must be rejected");
        assert!(
            err.contains("does not match its manifest"),
            "unexpected error: {err}"
        );
    }
}
