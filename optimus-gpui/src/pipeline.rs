//! Pipeline orchestration, config persistence, and cache helpers for `optimus-gpui`.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use optimus_agent::compiler::compile_extraction_logic_detailed;
use optimus_agent::{
    create_provider, discover_schema_from_spans, discover_schema_llm_with_config,
    load_compile_attempts, serialize_flat_graph, test_llm_connection, CompilationFailure,
    CompilationResult, CompileAttemptLog, CompileProgressEvent, CostTracker, LayoutManifest,
    LlmCallHistory, LlmCallRecord, LlmConnectionTest, OptimusConfig, SchemaDiscoveryOptions,
};
use optimus_core::{
    build_spatial_graph, detect_pdf_type, extract_spans_with_quality, generate_ascii_grid,
    generate_ascii_grid_with_config, GridConfig, GridFormat, PdfTypeResult, TextQualityReport,
    TextSpan,
};
use optimus_gpui::{pretty_json, DEFAULT_TEMPERATURE};
use optimus_router::{calculate_layout_id, is_layout_cached, is_valid_layout_id, LayoutDb};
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
    let (mut spans, quality) =
        extract_spans_with_quality(&path).map_err(|e| format!("extract spans: {e}"))?;
    let classification = detect_pdf_type(&path).unwrap_or_default();
    if spans.len() > config.core.max_spans {
        spans.truncate(config.core.max_spans);
    }

    let graph = build_spatial_graph(&spans);
    let flat_graph = serialize_flat_graph(&graph);
    let core_spans: Vec<TextSpan> = graph.nodes.iter().map(|n| n.span.clone()).collect();
    let layout_id = calculate_layout_id(&core_spans);
    let grid = generate_ascii_grid_with_config(
        &core_spans,
        GridConfig {
            x_bucket: config.core.grid_x_bucket,
            y_bucket: config.core.grid_y_bucket,
            include_font_size: config.core.include_font_size,
        },
        GridFormat::Ascii,
    );
    let is_cached = is_layout_cached(&layout_id, cache_dir)
        && optimus_agent::manifest_cache_current(&layout_id, cache_dir);

    let cached_details = if is_cached {
        load_cached_layout_details(&layout_id, cache_dir)
    } else {
        None
    };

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
        }) => {
            if let Ok(db) = LayoutDb::open(cache_dir) {
                let _ = db.store(layout_id, &wasm_bytes);
            }
            CompileOutcome {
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
            }
        }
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
) -> Result<serde_json::Value, String> {
    if !is_valid_layout_id(layout_id) {
        return Err(format!("invalid layout id: {layout_id:?}"));
    }
    let manifest_path = cache_dir.join(layout_id).join("manifest.json");
    let manifest: LayoutManifest = serde_json::from_str(
        &std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("read manifest {}: {e}", manifest_path.display()))?,
    )
    .map_err(|e| format!("parse manifest: {e}"))?;
    if manifest.cache_version != optimus_agent::CACHE_VERSION {
        return Err(format!(
            "cached layout is stale (v{} != v{}) — recompile",
            manifest.cache_version,
            optimus_agent::CACHE_VERSION
        ));
    }
    let wasm_path = cache_dir.join(format!("{}.wasm", layout_id));
    let wasm =
        std::fs::read(&wasm_path).map_err(|e| format!("read {}: {e}", wasm_path.display()))?;
    let output = host
        .execute_extraction(layout_id, &wasm, &manifest.flat_graph)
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
    paths
        .into_iter()
        .map(|path| {
            let file = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("?")
                .to_string();
            let ingested = match ingest(path, cache_dir, config) {
                Ok(ingested) => ingested,
                Err(error) => {
                    return BatchEntry {
                        file,
                        layout_id: String::new(),
                        success: false,
                        cached: false,
                        fields: 0,
                        error: Some(error),
                        record: None,
                        source_code: String::new(),
                        compile_report: None,
                    };
                }
            };

            let mut error = None;
            let mut cached = false;
            let mut source_code = String::new();
            let mut compile_report: Option<CompileReport> = None;
            let mut record = if ingested.is_cached {
                match extract(&ingested.layout_id, cache_dir, host) {
                    Ok(record) => {
                        cached = true;
                        if let Some(ref details) = ingested.cached_details {
                            source_code = details.source_code.clone();
                            compile_report = Some(details.to_compile_report());
                        }
                        Some(record)
                    }
                    Err(e) => {
                        error = Some(format!("cached extraction failed: {e}"));
                        None
                    }
                }
            } else {
                None
            };

            if record.is_none() {
                match infer_schema_for_batch(
                    &ingested.spans,
                    &ingested.grid,
                    custom_prompt,
                    config,
                    history,
                    event_tx,
                ) {
                    Ok(schema) => {
                        let compiled = compile(
                            &ingested.spans,
                            &ingested.flat_graph,
                            &ingested.layout_id,
                            &schema.schema,
                            cache_dir,
                            config,
                            history,
                            event_tx,
                            None,
                        );
                        source_code = compiled.source_code;
                        if compiled.report.succeeded {
                            match extract(&ingested.layout_id, cache_dir, host) {
                                Ok(value) => {
                                    record = Some(value);
                                    error = None;
                                }
                                Err(e) => error = Some(e),
                            }
                        } else {
                            error = compiled.report.error.clone();
                        }
                        compile_report = Some(compiled.report);
                    }
                    Err(e) => error = Some(e),
                }
            }

            let fields = record
                .as_ref()
                .and_then(|value| value.as_object())
                .map(|map| {
                    map.keys()
                        .filter(|key| key.as_str() != "_confidence")
                        .count()
                })
                .unwrap_or(0);
            BatchEntry {
                file,
                layout_id: ingested.layout_id,
                success: record.is_some(),
                cached,
                fields,
                error: record.is_none().then_some(error).flatten(),
                record,
                source_code,
                compile_report,
            }
        })
        .collect()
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

/// Collects cached layouts from both `LayoutDb` and `{cache_dir}/*/manifest.json`.
pub fn collect_cache_entries(cache_dir: &Path) -> Vec<CacheEntryInfo> {
    let mut ids = BTreeSet::new();
    if let Ok(db) = LayoutDb::open(cache_dir) {
        for id in db.list_layouts() {
            if is_valid_layout_id(&id) {
                ids.insert(id);
            }
        }
    }
    if let Ok(read_dir) = std::fs::read_dir(cache_dir) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("manifest.json").is_file() {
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
