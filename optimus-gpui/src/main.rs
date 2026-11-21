//! Optimus native desktop application, built directly on GPUI Kit.
//!
//! This replaces the former Tauri/Solid shell: it calls the same core, agent
//! and runtime crates in-process, with no IPC bridge.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{
    button::{Button, ButtonVariants},
    input::{Input, InputState, Textarea, TextareaState},
    label::Label,
    ActiveTheme,
};
use gpui_kit::*;

use optimus_agent::compiler::compile_extraction_logic_with_flat_graph;
use optimus_agent::{
    create_provider, discover_schema_from_spans, discover_schema_llm, serialize_flat_graph,
    CostTracker, OptimusConfig,
};
use optimus_core::{
    build_spatial_graph, detect_pdf_type, extract_spans_with_quality, generate_ascii_grid,
    generate_ascii_grid_with_config, GridConfig, GridFormat, PdfTypeResult, TextQualityReport,
    TextSpan,
};
use optimus_gpui::{
    clamp_tokens, csv_document, export_file_name, push_recent, record_cell, record_headers,
    value_text,
};
use optimus_router::{calculate_layout_id, is_layout_cached, LayoutDb};
use optimus_runtime::{parse_extracted_with_confidence, WasmHost};

const DEFAULT_SCHEMA: &str = r#"{"invoice_number":"string","date":"string","total":"string"}"#;

fn block_on<F: Future>(future: F) -> F::Output {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime")
    })
    .block_on(future)
}

// ---------------------------------------------------------------------------
// Pipeline (pure, Send functions run on GPUI's background executor)
// ---------------------------------------------------------------------------

struct IngestOutcome {
    path: PathBuf,
    spans: Vec<TextSpan>,
    grid: String,
    flat_graph: String,
    layout_id: String,
    is_cached: bool,
    classification: PdfTypeResult,
    quality: TextQualityReport,
}

fn ingest(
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

    Ok(IngestOutcome {
        path,
        spans,
        grid,
        flat_graph,
        layout_id,
        is_cached,
        classification,
        quality,
    })
}

struct SchemaOutcome {
    schema: String,
    provider: String,
    fallback: bool,
    cost_cents: u32,
    note: Option<String>,
}

fn infer_schema(
    spans: &[TextSpan],
    grid: &str,
    config: &OptimusConfig,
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
        match block_on(discover_schema_llm(
            &grid,
            Some(provider.as_ref()),
            None,
            None,
            None,
        )) {
            Ok((schema, usage)) => {
                return Ok(SchemaOutcome {
                    schema,
                    provider: provider.model_name().to_string(),
                    fallback: false,
                    cost_cents: usage.estimated_cost_cents,
                    note: None,
                });
            }
            Err(e) => {
                let schema = discover_schema_from_spans(spans);
                return Ok(SchemaOutcome {
                    schema,
                    provider: "heuristic".into(),
                    fallback: true,
                    cost_cents: 0,
                    note: Some(format!("LLM schema discovery failed: {e}")),
                });
            }
        }
    }

    Ok(SchemaOutcome {
        schema: discover_schema_from_spans(spans),
        provider: "heuristic".into(),
        fallback: true,
        cost_cents: 0,
        note: None,
    })
}

struct CompileOutcome {
    size_bytes: usize,
    compile_attempts: u32,
    extraction_attempts: u32,
    llm_fix_attempts: u32,
    cost_cents: u32,
}

fn compile(
    spans: &[TextSpan],
    flat_graph: &str,
    layout_id: &str,
    schema: &str,
    cache_dir: &Path,
    config: &OptimusConfig,
) -> Result<CompileOutcome, String> {
    let graph = build_spatial_graph(spans);
    let provider = create_provider(&config.llm);
    let mut tracker = CostTracker::default();
    let wasm = block_on(compile_extraction_logic_with_flat_graph(
        layout_id,
        &graph,
        Some(flat_graph),
        schema,
        cache_dir,
        &config.compilation,
        provider.as_deref(),
        &mut tracker,
        None,
        None,
    ))
    .map_err(|e| format!("compile: {e}"))?;

    let manifest = std::fs::read_to_string(cache_dir.join(layout_id).join("manifest.json"))
        .ok()
        .and_then(|json| serde_json::from_str::<optimus_agent::LayoutManifest>(&json).ok());
    let cost_cents = tracker
        .per_layout
        .get(layout_id)
        .map(|u| u.estimated_cost_cents)
        .unwrap_or(0);

    Ok(CompileOutcome {
        size_bytes: wasm.len(),
        compile_attempts: manifest.as_ref().map(|m| m.compile_attempts).unwrap_or(1),
        extraction_attempts: manifest
            .as_ref()
            .map(|m| m.extraction_attempts)
            .unwrap_or(1),
        llm_fix_attempts: manifest.as_ref().map(|m| m.llm_fix_count).unwrap_or(0),
        cost_cents,
    })
}

fn extract(layout_id: &str, cache_dir: &Path) -> Result<serde_json::Value, String> {
    let manifest_path = cache_dir.join(layout_id).join("manifest.json");
    let manifest: optimus_agent::LayoutManifest = serde_json::from_str(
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
    let host = WasmHost::new();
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

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CacheEntryInfo {
    id: String,
    schema: String,
    model: String,
    version: u32,
}

struct BatchEntry {
    file: String,
    layout_id: String,
    success: bool,
    cached: bool,
    fields: usize,
    error: Option<String>,
    record: Option<serde_json::Value>,
}

fn run_batch(paths: Vec<PathBuf>, cache_dir: &Path, config: &OptimusConfig) -> Vec<BatchEntry> {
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
                    };
                }
            };

            let mut error = None;
            let mut cached = false;
            let mut record = if ingested.is_cached {
                match extract(&ingested.layout_id, cache_dir) {
                    Ok(record) => {
                        cached = true;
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
                match infer_schema(&ingested.spans, &ingested.grid, config) {
                    Ok(schema) => {
                        match compile(
                            &ingested.spans,
                            &ingested.flat_graph,
                            &ingested.layout_id,
                            &schema.schema,
                            cache_dir,
                            config,
                        ) {
                            Ok(_) => match extract(&ingested.layout_id, cache_dir) {
                                Ok(value) => {
                                    record = Some(value);
                                    error = None;
                                }
                                Err(e) => error = Some(e),
                            },
                            Err(e) => error = Some(e),
                        }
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
            }
        })
        .collect()
}

struct OptimusApp {
    path: Option<PathBuf>,
    spans: Vec<TextSpan>,
    grid: String,
    flat_graph: String,
    layout_id: String,
    is_cached: bool,
    classification: Option<PdfTypeResult>,
    quality: Option<TextQualityReport>,
    schema_input: Entity<TextareaState>,
    api_key_input: Entity<InputState>,
    base_url_input: Entity<InputState>,
    model_input: Entity<InputState>,
    max_tokens_input: Entity<InputState>,
    settings_open: bool,
    record: Option<serde_json::Value>,
    status: String,
    provider_label: String,
    busy: bool,
    logs: Vec<String>,
    cache_entries: Vec<CacheEntryInfo>,
    batch_results: Vec<BatchEntry>,
    recent: Vec<PathBuf>,
    preview_page: u32,
    preview_span: Option<usize>,
    show_preview: bool,
    pending_open: Option<PathBuf>,
    cache_dir: PathBuf,
    config: OptimusConfig,
    task: Option<Task<()>>,
}

/// Loads `optimus.toml` (env overrides applied) and then the UI-saved
/// `config.json` from the cache directory, matching the old Tauri precedence.
fn provider_summary(config: &OptimusConfig) -> String {
    if config.llm.provider_enabled {
        format!("{} · {}", config.llm.model, config.llm.base_url)
    } else {
        "offline (heuristic + template)".into()
    }
}

fn recent_files_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("recent.json")
}

/// Loads the recent-document list, dropping entries whose file no longer exists.
fn load_recent(cache_dir: &Path) -> Vec<PathBuf> {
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

fn load_config(cache_dir: &Path) -> OptimusConfig {
    let file = dirs::config_dir()
        .map(|dir| dir.join("Optimus").join("optimus.toml"))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("optimus.toml"));
    let mut config = OptimusConfig::from_file(&file);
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
        }
    }
    config
}

impl OptimusApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cache_dir = dirs::data_dir()
            .map(|dir| dir.join("Optimus").join("cache"))
            .unwrap_or_else(|| PathBuf::from("optimus_cache"));
        let _ = std::fs::create_dir_all(&cache_dir);
        let config = load_config(&cache_dir);
        let schema_input =
            cx.new(|cx| TextareaState::new(window, cx).default_value(DEFAULT_SCHEMA));
        let api_key = config.llm.api_key.clone().unwrap_or_default();
        let base_url = config.llm.base_url.clone();
        let model = config.llm.model.clone();
        let max_tokens = config.llm.max_tokens_per_call.to_string();
        let api_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(api_key)
                .masked(true)
        });
        let base_url_input = cx.new(|cx| InputState::new(window, cx).default_value(base_url));
        let model_input = cx.new(|cx| InputState::new(window, cx).default_value(model));
        let max_tokens_input = cx.new(|cx| InputState::new(window, cx).default_value(max_tokens));

        let mut app = Self {
            path: None,
            spans: Vec::new(),
            grid: String::new(),
            flat_graph: String::new(),
            layout_id: String::new(),
            is_cached: false,
            classification: None,
            quality: None,
            schema_input,
            api_key_input,
            base_url_input,
            model_input,
            max_tokens_input,
            settings_open: false,
            record: None,
            status: "Ready — open a PDF to begin".into(),
            provider_label: provider_summary(&config),
            busy: false,
            logs: vec!["Optimus native UI (GPUI Kit) ready".into()],
            cache_entries: Vec::new(),
            batch_results: Vec::new(),
            recent: load_recent(&cache_dir),
            preview_page: 1,
            preview_span: None,
            show_preview: true,
            pending_open: None,
            cache_dir,
            config,
            task: None,
        };
        app.refresh_cache();
        app
    }

    fn refresh_cache(&mut self) {
        let mut entries = Vec::new();
        if let Ok(db) = LayoutDb::open(&self.cache_dir) {
            for id in db.list_layouts() {
                let manifest_path = self.cache_dir.join(&id).join("manifest.json");
                let manifest = std::fs::read_to_string(&manifest_path)
                    .ok()
                    .and_then(|json| {
                        serde_json::from_str::<optimus_agent::LayoutManifest>(&json).ok()
                    });
                entries.push(CacheEntryInfo {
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
                });
            }
        }
        self.cache_entries = entries;
    }

    fn delete_cache_entry(&mut self, id: &str, cx: &mut Context<Self>) {
        if !optimus_router::is_valid_layout_id(id) {
            self.log(format!("Refusing to delete invalid layout id {id:?}"));
            cx.notify();
            return;
        }
        if let Ok(db) = LayoutDb::open(&self.cache_dir) {
            let _ = db.remove(id);
        }
        let _ = std::fs::remove_dir_all(self.cache_dir.join(id));
        let _ = std::fs::remove_file(self.cache_dir.join(format!("{id}.wasm")));
        if self.layout_id == id {
            self.is_cached = false;
        }
        self.log(format!("Deleted cached layout {}", &id[..16.min(id.len())]));
        self.refresh_cache();
        cx.notify();
    }

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        let payload = serde_json::json!({
            "api_key": self.api_key_input.read(cx).value().to_string(),
            "base_url": self.base_url_input.read(cx).value().to_string(),
            "model": self.model_input.read(cx).value().to_string(),
            "max_tokens": clamp_tokens(&self.max_tokens_input.read(cx).value()),
        });
        let path = self.cache_dir.join("config.json");
        match std::fs::write(
            &path,
            serde_json::to_string_pretty(&payload).unwrap_or_default(),
        ) {
            Ok(()) => {
                self.config = load_config(&self.cache_dir);
                self.provider_label = provider_summary(&self.config);
                self.status = "LLM settings saved".into();
                self.log(format!("Saved {}", path.display()));
            }
            Err(error) => {
                self.status = "Saving settings failed".into();
                self.log(format!("ERROR: {error}"));
            }
        }
        cx.notify();
    }

    fn log(&mut self, message: impl Into<String>) {
        self.logs.push(message.into());
        if self.logs.len() > 500 {
            self.logs.drain(0..self.logs.len() - 500);
        }
    }

    fn schema_text(&self, cx: &Context<Self>) -> String {
        self.schema_input.read(cx).value().to_string()
    }

    fn open_pdf(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = "Choose a PDF…".into();
        self.log("Opening file picker");
        cx.notify();

        let cache_dir = self.cache_dir.clone();
        let config = self.config.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let picked = cx
                .background_spawn(async move {
                    rfd::FileDialog::new()
                        .add_filter("PDF", &["pdf"])
                        .pick_file()
                })
                .await;
            let Some(path) = picked else {
                let _ = this.update(cx, |app, cx| {
                    app.busy = false;
                    app.status = "Ready — open a PDF to begin".into();
                    app.log("File picker cancelled");
                    cx.notify();
                });
                return;
            };

            let result = cx
                .background_spawn(async move { ingest(path, &cache_dir, &config) })
                .await;
            let _ = this.update(cx, |app, cx| app.apply_ingest(result, cx));
        }));
    }

    fn load_document(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = format!("Loading {}…", path.display());
        self.log(format!("Opening {}", path.display()));
        cx.notify();

        let cache_dir = self.cache_dir.clone();
        let config = self.config.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { ingest(path, &cache_dir, &config) })
                .await;
            let _ = this.update(cx, |app, cx| app.apply_ingest(result, cx));
        }));
    }

    fn apply_ingest(&mut self, result: Result<IngestOutcome, String>, cx: &mut Context<Self>) {
        self.busy = false;
        match result {
            Ok(outcome) => {
                self.status = format!(
                    "Loaded {} spans · layout {}",
                    outcome.spans.len(),
                    &outcome.layout_id[..16.min(outcome.layout_id.len())]
                );
                self.log(format!("Ingested {}", outcome.path.display()));
                if outcome.quality.has_encoding_issues {
                    self.log(format!(
                        "Warning: garbled text on pages {:?}",
                        outcome.quality.pages_needing_ocr
                    ));
                }
                if outcome.classification.ocr_recommended {
                    self.log(format!(
                        "OCR recommended ({:?}) for pages {:?}",
                        outcome.classification.pdf_type, outcome.classification.pages_needing_ocr
                    ));
                }
                let loaded = outcome.path.clone();
                self.path = Some(outcome.path);
                self.remember_recent(&loaded);
                self.spans = outcome.spans;
                self.grid = outcome.grid;
                self.flat_graph = outcome.flat_graph;
                self.layout_id = outcome.layout_id;
                self.is_cached = outcome.is_cached;
                self.classification = Some(outcome.classification);
                self.quality = Some(outcome.quality);
                self.record = None;
                self.batch_results.clear();
                self.preview_page = 1;
                self.preview_span = None;
            }
            Err(error) => {
                self.status = "Ingest failed".into();
                self.log(format!("ERROR: {error}"));
            }
        }
        cx.notify();
    }

    fn remember_recent(&mut self, path: &Path) {
        push_recent(&mut self.recent, path, 10);
        let items: Vec<String> = self
            .recent
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        if let Ok(json) = serde_json::to_string_pretty(&items) {
            let _ = std::fs::write(recent_files_path(&self.cache_dir), json);
        }
    }

    fn export_csv(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (csv, default_name) = if !self.batch_results.is_empty() {
            let records: Vec<serde_json::Value> = self
                .batch_results
                .iter()
                .filter_map(|entry| entry.record.clone())
                .collect();
            let fields = record_headers(&records);
            let mut headers = vec![
                "file".to_string(),
                "status".to_string(),
                "cached".to_string(),
                "fields".to_string(),
                "layout_id".to_string(),
            ];
            headers.extend(fields.iter().cloned());
            let rows: Vec<Vec<String>> = self
                .batch_results
                .iter()
                .map(|entry| {
                    let mut row = vec![
                        entry.file.clone(),
                        if entry.success { "ok" } else { "failed" }.to_string(),
                        entry.cached.to_string(),
                        entry.fields.to_string(),
                        entry.layout_id.clone(),
                    ];
                    for field in &fields {
                        row.push(
                            entry
                                .record
                                .as_ref()
                                .map(|record| record_cell(record, field))
                                .unwrap_or_default(),
                        );
                    }
                    row
                })
                .collect();
            (
                csv_document(&headers, &rows),
                export_file_name(None, "batch"),
            )
        } else if let Some(record) = &self.record {
            let fields = record_headers(std::slice::from_ref(record));
            let row: Vec<String> = fields
                .iter()
                .map(|field| record_cell(record, field))
                .collect();
            let csv = csv_document(&fields, &[row]);
            (csv, export_file_name(self.path.as_deref(), "results"))
        } else {
            self.log("Nothing to export: run Extract or Batch PDFs first");
            cx.notify();
            return;
        };

        let start_dir = self
            .path
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf);
        self.status = format!("Exporting {default_name}…");
        self.log(format!("Exporting CSV as {default_name}"));
        cx.notify();

        self.task = Some(cx.spawn(async move |this, cx| {
            let picked = cx
                .background_spawn(async move {
                    let mut dialog = rfd::FileDialog::new()
                        .add_filter("CSV", &["csv"])
                        .set_file_name(default_name.as_str());
                    if let Some(dir) = start_dir {
                        dialog = dialog.set_directory(dir);
                    }
                    dialog.save_file()
                })
                .await;
            let Some(path) = picked else {
                let _ = this.update(cx, |app, cx| {
                    app.status = "CSV export cancelled".into();
                    app.log("CSV export cancelled");
                    cx.notify();
                });
                return;
            };
            let result = std::fs::write(&path, csv);
            let _ = this.update(cx, |app, cx| {
                match result {
                    Ok(()) => {
                        app.status = format!("Exported {}", path.display());
                        app.log(format!("Wrote {}", path.display()));
                    }
                    Err(error) => {
                        app.status = "CSV export failed".into();
                        app.log(format!("ERROR: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    fn open_batch(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = "Choose PDFs for batch extraction…".into();
        self.log("Opening batch file picker");
        cx.notify();

        let cache_dir = self.cache_dir.clone();
        let config = self.config.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let picked = cx
                .background_spawn(async move {
                    rfd::FileDialog::new()
                        .add_filter("PDF", &["pdf"])
                        .pick_files()
                })
                .await;
            let Some(paths) = picked.filter(|paths| !paths.is_empty()) else {
                let _ = this.update(cx, |app, cx| {
                    app.busy = false;
                    app.status = "Ready — open a PDF to begin".into();
                    app.log("Batch file picker cancelled");
                    cx.notify();
                });
                return;
            };

            let results = cx
                .background_spawn(async move { run_batch(paths, &cache_dir, &config) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.busy = false;
                let ok = results.iter().filter(|entry| entry.success).count();
                app.status = format!("Batch complete: {ok}/{} succeeded", results.len());
                for entry in &results {
                    match (&entry.error, entry.success) {
                        (_, true) => app.log(format!(
                            "{}: {} fields{}",
                            entry.file,
                            entry.fields,
                            if entry.cached { " (cached)" } else { "" }
                        )),
                        (Some(error), false) => app.log(format!("{}: ERROR {error}", entry.file)),
                        _ => app.log(format!("{}: failed", entry.file)),
                    }
                }
                app.record = None;
                app.batch_results = results;
                app.refresh_cache();
                cx.notify();
            });
        }));
    }

    fn infer_schema(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.spans.is_empty() {
            if self.spans.is_empty() {
                self.log("No spans loaded: open a PDF first");
                cx.notify();
            }
            return;
        }
        self.busy = true;
        self.status = "Inferring schema…".into();
        self.log("Running schema inference");
        cx.notify();

        let spans = self.spans.clone();
        let grid = self.grid.clone();
        let config = self.config.clone();
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { infer_schema(&spans, &grid, &config) })
                .await;
            let _ = this.update_in(cx, |app, window, cx| {
                app.busy = false;
                match result {
                    Ok(outcome) => {
                        app.status = format!(
                            "Schema inferred via {} ({})",
                            outcome.provider,
                            if outcome.fallback { "fallback" } else { "LLM" }
                        );
                        app.provider_label = outcome.provider;
                        app.schema_input.update(cx, |state, cx| {
                            state.set_value(outcome.schema.clone(), window, cx);
                        });
                        if let Some(note) = outcome.note {
                            app.log(note);
                        }
                        app.log(format!(
                            "Schema: {} ({} cents)",
                            outcome.schema, outcome.cost_cents
                        ));
                    }
                    Err(error) => {
                        app.status = "Schema inference failed".into();
                        app.log(format!("ERROR: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    fn compile(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.spans.is_empty() || self.layout_id.is_empty() {
            if self.spans.is_empty() {
                self.log("No spans loaded: open a PDF first");
                cx.notify();
            }
            return;
        }
        let schema = self.schema_text(cx);
        self.busy = true;
        self.status = "Compiling extraction module…".into();
        self.log(format!(
            "Compiling layout {}",
            &self.layout_id[..16.min(self.layout_id.len())]
        ));
        cx.notify();

        let spans = self.spans.clone();
        let flat_graph = self.flat_graph.clone();
        let layout_id = self.layout_id.clone();
        let cache_dir = self.cache_dir.clone();
        let config = self.config.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    compile(
                        &spans,
                        &flat_graph,
                        &layout_id,
                        &schema,
                        &cache_dir,
                        &config,
                    )
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.busy = false;
                match result {
                    Ok(outcome) => {
                        app.is_cached = true;
                        app.refresh_cache();
                        app.status = format!(
                            "Compiled {} bytes ({} attempts)",
                            outcome.size_bytes, outcome.compile_attempts
                        );
                        app.log(format!(
                            "Compiled {} bytes · compile {} · validate {} · fixes {} · {} cents",
                            outcome.size_bytes,
                            outcome.compile_attempts,
                            outcome.extraction_attempts,
                            outcome.llm_fix_attempts,
                            outcome.cost_cents
                        ));
                    }
                    Err(error) => {
                        app.status = "Compile failed".into();
                        app.log(format!("ERROR: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    fn extract(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.layout_id.is_empty() {
            self.log("Compile a module first");
            cx.notify();
            return;
        }
        self.busy = true;
        self.status = "Extracting…".into();
        self.log("Running cached extraction module");
        cx.notify();

        let layout_id = self.layout_id.clone();
        let cache_dir = self.cache_dir.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { extract(&layout_id, &cache_dir) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.busy = false;
                match result {
                    Ok(record) => {
                        let fields = record
                            .as_object()
                            .map(|o| o.keys().filter(|k| *k != "_confidence").count())
                            .unwrap_or(0);
                        app.status = format!("Extracted {fields} fields");
                        app.log(format!(
                            "Extraction complete: {}",
                            serde_json::to_string(&record).unwrap_or_default()
                        ));
                        app.record = Some(record);
                        app.batch_results.clear();
                    }
                    Err(error) => {
                        app.status = "Extraction failed".into();
                        app.log(format!("ERROR: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    fn clear_cache(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        // Best-effort: the sled/cache handles are per-operation, so replacing
        // the directory is safe between actions.
        let result = std::fs::remove_dir_all(&self.cache_dir).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        });
        match result.and_then(|_| std::fs::create_dir_all(&self.cache_dir)) {
            Ok(()) => {
                self.is_cached = false;
                self.refresh_cache();
                self.status = "Cache cleared".into();
                self.log(format!("Cleared {}", self.cache_dir.display()));
            }
            Err(error) => {
                self.status = "Clear cache failed".into();
                self.log(format!("ERROR: {error}"));
            }
        }
        cx.notify();
    }
}

// ---------------------------------------------------------------------------
// Rendering helpers
// ---------------------------------------------------------------------------

fn result_rows(record: &serde_json::Value) -> Vec<AnyElement> {
    let mut rows: Vec<AnyElement> = Vec::new();
    let Some(map) = record.as_object() else {
        rows.push(div().child(value_text(record)).into_any_element());
        return rows;
    };
    let confidence = map.get("_confidence").and_then(|v| v.as_object());

    for (key, value) in map {
        if key == "_confidence" {
            continue;
        }
        if let serde_json::Value::Array(items) = value {
            if items.iter().all(|item| item.is_object()) {
                rows.push(
                    div()
                        .mt_3()
                        .font_bold()
                        .child(format!("{} ({} rows)", key, items.len()))
                        .into_any_element(),
                );
                for (i, item) in items.iter().take(100).enumerate() {
                    let text = item
                        .as_object()
                        .map(|obj| {
                            obj.iter()
                                .map(|(k, v)| format!("{k}: {}", value_text(v)))
                                .collect::<Vec<_>>()
                                .join("   |   ")
                        })
                        .unwrap_or_else(|| value_text(item));
                    rows.push(
                        div()
                            .pl_3()
                            .py_1()
                            .border_b_1()
                            .child(format!("{:>3}. {text}", i + 1))
                            .into_any_element(),
                    );
                }
                continue;
            }
        }
        let label = confidence
            .and_then(|levels| levels.get(key))
            .and_then(|level| level.as_str())
            .map(|level| format!("{}  [{level}]", key))
            .unwrap_or_else(|| key.clone());
        rows.push(
            div()
                .flex()
                .gap_3()
                .py_1()
                .border_b_1()
                .child(div().w(px(220.)).font_bold().child(label))
                .child(div().flex_1().child(value_text(value)))
                .into_any_element(),
        );
    }
    rows
}

fn batch_rows(entries: &[BatchEntry]) -> Vec<AnyElement> {
    entries
        .iter()
        .map(|entry| {
            let status = if entry.success { "OK" } else { "FAIL" };
            let detail = entry
                .error
                .clone()
                .or_else(|| {
                    entry.record.as_ref().map(|record| {
                        let text = serde_json::to_string(record).unwrap_or_default();
                        if text.chars().count() > 240 {
                            format!("{}…", text.chars().take(240).collect::<String>())
                        } else {
                            text
                        }
                    })
                })
                .unwrap_or_default();
            let layout = if entry.layout_id.is_empty() {
                "—".to_string()
            } else {
                entry.layout_id[..12.min(entry.layout_id.len())].to_string()
            };
            div()
                .py_2()
                .border_b_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .child(div().w(px(48.)).font_bold().child(status))
                        .child(div().flex_1().child(entry.file.clone()))
                        .child(div().text_sm().child(format!(
                            "{layout} · {} fields{}",
                            entry.fields,
                            if entry.cached { " · cached" } else { "" }
                        ))),
                )
                .child(div().text_sm().child(detail))
                .into_any_element()
        })
        .collect()
}

fn log_rows(logs: &[String]) -> Vec<AnyElement> {
    logs.iter()
        .rev()
        .take(120)
        .map(|line| {
            div()
                .py_1()
                .text_sm()
                .child(line.clone())
                .into_any_element()
        })
        .collect()
}

impl OptimusApp {
    fn preview_panel(&self, cx: &mut Context<Self>) -> Div {
        let mut pages: Vec<u32> = self.spans.iter().filter_map(|span| span.page).collect();
        pages.sort_unstable();
        pages.dedup();
        let current = if pages.contains(&self.preview_page) {
            self.preview_page
        } else {
            pages.first().copied().unwrap_or(1)
        };

        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for span in self
            .spans
            .iter()
            .filter(|span| span.page.unwrap_or(1) == current)
        {
            min_x = min_x.min(span.x0);
            min_y = min_y.min(span.y0);
            max_x = max_x.max(span.x1);
            max_y = max_y.max(span.y1);
        }

        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .child(Label::new(format!("Layout preview · page {current}")))
            .children(
                pages
                    .iter()
                    .take(20)
                    .map(|&page| {
                        Button::new(format!("preview-page-{page}"))
                            .label(page.to_string())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.preview_page = page;
                                this.preview_span = None;
                                cx.notify();
                            }))
                            .into_any_element()
                    })
                    .collect::<Vec<_>>(),
            );

        if max_x <= min_x || max_y <= min_y {
            return div()
                .flex()
                .flex_col()
                .gap_1()
                .child(header)
                .child(div().text_sm().child("No spans on this page"));
        }

        const CANVAS_W: f32 = 620.0;
        const CANVAS_H: f32 = 240.0;
        let pad = 8.0;
        let page_w = (max_x - min_x).max(1.0);
        let page_h = (max_y - min_y).max(1.0);
        let scale = ((CANVAS_W - pad * 2.0) / page_w).min((CANVAS_H - pad * 2.0) / page_h);
        let offset_x = (CANVAS_W - page_w * scale) / 2.0;

        let boxes: Vec<AnyElement> = self
            .spans
            .iter()
            .enumerate()
            .filter(|(_, span)| span.page.unwrap_or(1) == current)
            .map(|(index, span)| {
                let selected = self.preview_span == Some(index);
                let left = offset_x + (span.x0 - min_x) * scale;
                let top = pad + (max_y - span.y1) * scale;
                let width = ((span.x1 - span.x0) * scale).max(2.0);
                let height = ((span.y1 - span.y0) * scale).max(2.0);
                div()
                    .id(format!("preview-span-{index}"))
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(width))
                    .h(px(height))
                    .bg(if selected {
                        rgba(0xf59e0b66)
                    } else {
                        rgba(0x3b82f633)
                    })
                    .border_1()
                    .border_color(if selected {
                        rgba(0xf59e0b)
                    } else {
                        rgba(0x3b82f699)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.preview_span = Some(index);
                        this.preview_page = current;
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect();

        let caption = self
            .preview_span
            .and_then(|index| self.spans.get(index))
            .map(|span| {
                format!(
                    "\"{}\" · x {:.0}–{:.0} · y {:.0}–{:.0} · {:.1}pt",
                    span.text, span.x0, span.x1, span.y0, span.y1, span.font_size
                )
            })
            .unwrap_or_else(|| "Click a span to inspect its text and bounds".into());

        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(header)
            .child(
                div()
                    .id("preview-canvas")
                    .relative()
                    .w(px(CANVAS_W))
                    .h(px(CANVAS_H))
                    .overflow_hidden()
                    .bg(rgb(0xffffff))
                    .border_1()
                    .border_color(rgb(0xd4d4d8))
                    .children(boxes),
            )
            .child(div().text_sm().child(caption))
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> Div {
        let field = |label: &str, input: &Entity<InputState>, hint: &str| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(Label::new(label.to_string()))
                .child(Input::new(input).h(px(34.)))
                .child(div().text_sm().child(hint.to_string()))
        };

        let cache_rows: Vec<AnyElement> = self
            .cache_entries
            .iter()
            .map(|entry| {
                let id = entry.id.clone();
                let short = id[..16.min(id.len())].to_string();
                let schema = entry.schema.replace(['\n', '\r'], " ");
                let snippet: String = if schema.chars().count() > 90 {
                    format!("{}…", schema.chars().take(90).collect::<String>())
                } else {
                    schema
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .w(px(56.))
                            .font_bold()
                            .child(format!("v{}", entry.version)),
                    )
                    .child(
                        div().flex_1().flex_col().child(Label::new(short)).child(
                            div()
                                .text_sm()
                                .child(format!("{} · {}", entry.model, snippet)),
                        ),
                    )
                    .child(
                        Button::new(format!("delete-{id}"))
                            .label("Delete")
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.delete_cache_entry(&id, cx)),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                div()
                    .h(px(56.))
                    .px_4()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(Label::new("Settings"))
                    .child(
                        Button::new("settings-back-top")
                            .label("Back")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_open = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .p_6()
                    .w(px(640.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(Label::new("LLM provider"))
                    .child(field(
                        "API key",
                        &self.api_key_input,
                        "Stored in {cache}/config.json. Leave blank to use OPTIMUS_LLM_API_KEY or optimus.toml.",
                    ))
                    .child(field(
                        "Base URL",
                        &self.base_url_input,
                        "OpenAI-compatible endpoint. OpenCode Go: https://opencode.ai/inference/go/openai/v1",
                    ))
                    .child(field(
                        "Model",
                        &self.model_input,
                        "e.g. glm-5.3-flash, deepseek-v4.1-flash, gpt-4o-mini",
                    ))
                    .child(field(
                        "Max output tokens",
                        &self.max_tokens_input,
                        "1–16384. Reasoning models need headroom (default 16384).",
                    ))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .mt_2()
                            .child(
                                Button::new("settings-save")
                                    .primary()
                                    .label("Save settings")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_settings(cx)
                                    })),
                            )
                            .child(
                                Button::new("settings-back")
                                    .label("Back")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings_open = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .mt_3()
                            .font_bold()
                            .child(format!("Cached layouts ({})", self.cache_entries.len())),
                    )
                    .child(if self.cache_entries.is_empty() {
                        div()
                            .text_sm()
                            .child("No cached layouts yet")
                            .into_any_element()
                    } else {
                        div()
                            .id("cache-list")
                            .max_h(px(220.))
                            .overflow_y_scroll()
                            .children(cache_rows)
                            .into_any_element()
                    })
                    .child(div().mt_2().text_sm().child(format!(
                        "Cache: {}",
                        self.cache_dir.display()
                    ))),
            )
    }
}

impl Render for OptimusApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(path) = self.pending_open.take() {
            self.load_document(path, cx);
        }
        if self.settings_open {
            return self.render_settings(cx);
        }
        let path = self
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "No document".into());
        let layout = if self.layout_id.is_empty() {
            "—".to_string()
        } else {
            self.layout_id[..16.min(self.layout_id.len())].to_string()
        };
        let pdf_type = self
            .classification
            .as_ref()
            .map(|c| c.pdf_type.as_str().to_string())
            .unwrap_or_else(|| "—".into());
        let quality = self
            .quality
            .as_ref()
            .map(|q| {
                if q.has_encoding_issues {
                    format!("OCR pages: {:?}", q.pages_needing_ocr)
                } else {
                    "clean".into()
                }
            })
            .unwrap_or_else(|| "—".into());
        let cache = if self.is_cached { "cached" } else { "new" };
        let (result_title, record_rows) = if !self.batch_results.is_empty() {
            ("Batch results", batch_rows(&self.batch_results))
        } else {
            (
                "Extraction results",
                self.record.as_ref().map(result_rows).unwrap_or_else(|| {
                    vec![div().child("Run Extract to see results").into_any_element()]
                }),
            )
        };
        let logs = log_rows(&self.logs);

        let recent_rows: Vec<AnyElement> = self
            .recent
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("?")
                    .to_string();
                let path = path.clone();
                div()
                    .id(format!("recent-{index}"))
                    .cursor_pointer()
                    .py_1()
                    .text_sm()
                    .child(name)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.load_document(path.clone(), cx)),
                    )
                    .into_any_element()
            })
            .collect();
        let recent_section: AnyElement = if recent_rows.is_empty() {
            div().text_sm().child("No recent files").into_any_element()
        } else {
            div()
                .id("recent")
                .max_h(px(96.))
                .overflow_y_scroll()
                .children(recent_rows)
                .into_any_element()
        };

        let info_row = |label: &str, value: String| {
            div()
                .flex()
                .justify_between()
                .gap_2()
                .py_1()
                .child(Label::new(label.to_string()))
                .child(div().text_sm().child(value))
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                div()
                    .h(px(56.))
                    .px_4()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(Label::new("Optimus"))
                            .child(div().text_sm().child("Native extraction workspace")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(div().text_sm().child(self.status.clone()))
                            .child(div().text_sm().child(self.provider_label.clone()))
                            .child(Button::new("settings").label("Settings").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.settings_open = true;
                                    cx.notify();
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .w(px(430.))
                            .h_full()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_3()
                            .border_r_1()
                            .border_color(cx.theme().border)
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        Button::new("open").primary().label("Open PDF").on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.open_pdf(window, cx)
                                            }),
                                        ),
                                    )
                                    .child(Button::new("infer").label("Infer Schema").on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.infer_schema(window, cx)
                                        }),
                                    ))
                                    .child(
                                        Button::new("compile").label("Compile").on_click(
                                            cx.listener(|this, _, _, cx| this.compile(cx)),
                                        ),
                                    )
                                    .child(
                                        Button::new("extract").label("Extract").on_click(
                                            cx.listener(|this, _, _, cx| this.extract(cx)),
                                        ),
                                    )
                                    .child(Button::new("batch").label("Batch PDFs").on_click(
                                        cx.listener(|this, _, _, cx| this.open_batch(cx)),
                                    ))
                                    .child(Button::new("clear").label("Clear Cache").on_click(
                                        cx.listener(|this, _, _, cx| this.clear_cache(cx)),
                                    )),
                            )
                            .child(info_row("Document", path))
                            .child(info_row("Layout", layout))
                            .child(info_row("Spans", self.spans.len().to_string()))
                            .child(info_row("PDF type", pdf_type))
                            .child(info_row("Quality", quality))
                            .child(info_row("Format", cache.into()))
                            .child(div().mt_2().font_bold().child("Recent files"))
                            .child(recent_section)
                            .child(div().mt_2().font_bold().child("Extraction schema"))
                            .child(Textarea::new(&self.schema_input).h(px(190.)))
                            .child(div().mt_2().font_bold().child("Activity"))
                            .child(
                                div()
                                    .id("activity")
                                    .flex_1()
                                    .overflow_y_scroll()
                                    .children(logs),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .p_4()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(div().font_bold().child(result_title))
                                    .child(
                                        div()
                                            .flex()
                                            .gap_2()
                                            .child(
                                                Button::new("export-csv")
                                                    .label("Export CSV")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.export_csv(cx)
                                                    })),
                                            )
                                            .child(
                                                Button::new("toggle-preview")
                                                    .label(if self.show_preview {
                                                        "Hide preview"
                                                    } else {
                                                        "Show preview"
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.show_preview = !this.show_preview;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("results")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .children(record_rows),
                            )
                            .child(if self.show_preview {
                                self.preview_panel(cx).into_any_element()
                            } else {
                                div().into_any_element()
                            }),
                    ),
            )
    }
}

/// Headless pipeline check: `optimus --self-test <pdf>`.
fn self_test(path: &Path) -> Result<(), String> {
    let cache_dir =
        std::env::temp_dir().join(format!("optimus-gpui-selftest-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&cache_dir);
    let config = load_config(&cache_dir);

    let ingested = ingest(path.to_path_buf(), &cache_dir, &config)?;
    eprintln!(
        "ingest: {} spans, layout {}, pdf_type {:?}, cached={}",
        ingested.spans.len(),
        &ingested.layout_id[..16.min(ingested.layout_id.len())],
        ingested.classification.pdf_type,
        ingested.is_cached
    );

    let schema = infer_schema(&ingested.spans, &ingested.grid, &config)?;
    eprintln!("schema ({}): {}", schema.provider, schema.schema);

    let compiled = compile(
        &ingested.spans,
        &ingested.flat_graph,
        &ingested.layout_id,
        &schema.schema,
        &cache_dir,
        &config,
    )?;
    eprintln!(
        "compile: {} bytes, {} attempts, {} cents",
        compiled.size_bytes, compiled.compile_attempts, compiled.cost_cents
    );

    let record = extract(&ingested.layout_id, &cache_dir)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&record).unwrap_or_default()
    );

    let _ = std::fs::remove_dir_all(&cache_dir);
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|arg| arg == "--self-test") {
        let Some(path) = args.get(pos + 1) else {
            eprintln!("usage: optimus --self-test <file.pdf>");
            std::process::exit(2);
        };
        match self_test(Path::new(path)) {
            Ok(()) => std::process::exit(0),
            Err(error) => {
                eprintln!("self-test failed: {error}");
                std::process::exit(1);
            }
        }
    }

    let startup_path = args
        .iter()
        .skip(1)
        .find(|arg| !arg.starts_with('-'))
        .map(PathBuf::from)
        .filter(|path| path.is_file());

    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("Optimus — Document Extraction".into()),
            ..Default::default()
        }),
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(100.), px(80.)),
            size(px(1280.), px(860.)),
        ))),
        ..Default::default()
    };

    application().with_assets(assets::Assets).run(|cx| {
        init(cx);
        open_window(options, cx, move |window, cx| {
            cx.new(move |cx| {
                let mut app = OptimusApp::new(window, cx);
                app.pending_open = startup_path;
                app
            })
        })
        .expect("failed to open Optimus window");
    });
}
