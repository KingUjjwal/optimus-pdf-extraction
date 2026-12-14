//! Optimus native desktop application, built directly on GPUI Kit.
//!
//! Calls `optimus-core`, `optimus-router`, `optimus-agent`, and `optimus-runtime`
//! in-process, with no IPC bridge.

mod panels;
mod pipeline;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::component::{
    input::{InputState, TextareaState},
    ActiveTheme, Theme, ThemeMode,
};
use gpui_kit::*;

use optimus_agent::{
    discover_schema_from_spans, CompileAttemptLog, CompileProgressEvent, LlmCallHistory,
    LlmCallRecord, OptimusConfig,
};
use optimus_core::{PdfTypeResult, TextQualityReport, TextSpan};
use optimus_gpui::{
    clamp_temperature, clamp_tokens, csv_document, export_file_name, format_bytes, pretty_json,
    push_recent, record_cell, record_headers, schema_diff_summary, short_id,
};
use optimus_runtime::WasmHost;

use pipeline::{
    collect_cache_entries, compile, extract, infer_schema, infer_schema_with_options, ingest,
    load_base_config, load_config, load_recent, provider_summary, recent_files_path, run_batch,
    test_connection, BatchEntry, CacheEntryInfo, CompileOutcome, CompileReport, IngestOutcome,
};

const DEFAULT_SCHEMA: &str = r#"{
  "invoice_number": "string",
  "date": "string",
  "total": "string"
}"#;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusKind {
    Idle,
    Busy,
    Success,
    Warning,
    Error,
}

#[derive(Clone)]
pub(crate) struct SchemaAttempt {
    pub index: usize,
    pub source_label: String,
    pub mode_label: String,
    pub temperature: Option<f32>,
    pub schema: String,
    pub diff_summary: String,
    pub cost_cents: u32,
    pub tokens_summary: String,
}

pub(crate) struct OptimusApp {
    pub(crate) path: Option<PathBuf>,
    pub(crate) spans: Vec<TextSpan>,
    pub(crate) grid: String,
    pub(crate) flat_graph: String,
    pub(crate) layout_id: String,
    pub(crate) is_cached: bool,
    pub(crate) classification: Option<PdfTypeResult>,
    pub(crate) quality: Option<TextQualityReport>,

    pub(crate) schema_prompt_input: Entity<InputState>,
    pub(crate) schema_input: Entity<TextareaState>,
    pub(crate) schema_source: String,
    pub(crate) schema_error: Option<String>,
    pub(crate) schema_history: Vec<SchemaAttempt>,
    pub(crate) schema_variation_counter: u64,
    pub(crate) schema_history_open: bool,

    pub(crate) api_key_input: Entity<InputState>,
    pub(crate) base_url_input: Entity<InputState>,
    pub(crate) model_input: Entity<InputState>,
    pub(crate) max_tokens_input: Entity<InputState>,
    pub(crate) temperature_input: Entity<InputState>,
    pub(crate) settings_open: bool,
    pub(crate) connection_test_status: Option<Result<String, String>>,

    pub(crate) active_tab: usize,
    pub(crate) record: Option<serde_json::Value>,
    pub(crate) batch_results: Vec<BatchEntry>,
    pub(crate) selected_batch_index: Option<usize>,
    pub(crate) source_code: String,
    pub(crate) compile_report: Option<CompileReport>,
    pub(crate) live_compile_attempts: Vec<CompileAttemptLog>,
    pub(crate) selected_compile_attempt: Option<usize>,
    pub(crate) live_compile_stage: Option<String>,
    pub(crate) compiler_output_open: bool,
    pub(crate) llm_history: Arc<LlmCallHistory>,
    pub(crate) llm_calls: Vec<LlmCallRecord>,

    pub(crate) status: String,
    pub(crate) status_kind: StatusKind,
    pub(crate) provider_label: String,
    pub(crate) busy: bool,
    pub(crate) confirm_clear_cache: bool,
    pub(crate) logs: Vec<String>,
    pub(crate) cache_entries: Vec<CacheEntryInfo>,
    pub(crate) recent: Vec<PathBuf>,
    pub(crate) preview_page: u32,
    pub(crate) preview_span: Option<usize>,
    pub(crate) pending_open: Option<PathBuf>,
    pub(crate) cache_dir: PathBuf,
    pub(crate) config: OptimusConfig,
    pub(crate) wasm_host: Arc<WasmHost>,
    pub(crate) task: Option<Task<()>>,
}

impl OptimusApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cache_dir = dirs::data_dir()
            .map(|dir| dir.join("Optimus").join("cache"))
            .unwrap_or_else(|| PathBuf::from("optimus_cache"));
        let _ = std::fs::create_dir_all(&cache_dir);
        let config = load_config(&cache_dir);

        let schema_prompt_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(
                "Optional instructions (e.g. extract invoice #, vendor, line items)...",
            )
        });
        let schema_input =
            cx.new(|cx| TextareaState::new(window, cx).default_value(DEFAULT_SCHEMA));

        let api_key = config.llm.api_key.clone().unwrap_or_default();
        let base_url = config.llm.base_url.clone();
        let model = config.llm.model.clone();
        let max_tokens = config.llm.max_tokens_per_call.to_string();
        let temperature = format!("{}", config.llm.temperature);

        let api_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(api_key)
                .masked(true)
        });
        let base_url_input = cx.new(|cx| InputState::new(window, cx).default_value(base_url));
        let model_input = cx.new(|cx| InputState::new(window, cx).default_value(model));
        let max_tokens_input = cx.new(|cx| InputState::new(window, cx).default_value(max_tokens));
        let temperature_input = cx.new(|cx| InputState::new(window, cx).default_value(temperature));

        let llm_history = Arc::new(LlmCallHistory::with_persistence(
            200,
            &cache_dir.join("llm_history.jsonl"),
        ));
        let llm_calls = llm_history.recent(100);

        let mut app = Self {
            path: None,
            spans: Vec::new(),
            grid: String::new(),
            flat_graph: String::new(),
            layout_id: String::new(),
            is_cached: false,
            classification: None,
            quality: None,
            schema_prompt_input,
            schema_input,
            schema_source: "Default".into(),
            schema_error: None,
            schema_history: Vec::new(),
            schema_variation_counter: 0,
            schema_history_open: false,
            api_key_input,
            base_url_input,
            model_input,
            max_tokens_input,
            temperature_input,
            settings_open: false,
            connection_test_status: None,
            active_tab: 0,
            record: None,
            batch_results: Vec::new(),
            selected_batch_index: None,
            source_code: String::new(),
            compile_report: None,
            live_compile_attempts: Vec::new(),
            selected_compile_attempt: None,
            live_compile_stage: None,
            compiler_output_open: false,
            llm_history,
            llm_calls,
            status: "Ready — open a PDF to begin".into(),
            status_kind: StatusKind::Idle,
            provider_label: provider_summary(&config),
            busy: false,
            confirm_clear_cache: false,
            logs: vec!["Optimus native UI (GPUI Kit) ready".into()],
            cache_entries: Vec::new(),
            recent: load_recent(&cache_dir),
            preview_page: 1,
            preview_span: None,
            pending_open: None,
            cache_dir,
            config,
            wasm_host: Arc::new(WasmHost::new()),
            task: None,
        };
        app.refresh_cache();
        app
    }

    pub(crate) fn refresh_cache(&mut self) {
        self.cache_entries = collect_cache_entries(&self.cache_dir);
    }

    pub(crate) fn sync_llm_calls(&mut self) {
        self.llm_calls = self.llm_history.recent(100);
    }

    fn push_live_llm_call(&mut self, record: LlmCallRecord) {
        self.llm_calls.insert(0, record);
        self.llm_calls.truncate(100);
    }

    fn apply_compile_progress(&mut self, event: CompileProgressEvent) {
        match event {
            CompileProgressEvent::CodeGenerated { code, model, lines } => {
                self.source_code = code;
                self.live_compile_stage = Some(format!(
                    "Generated {lines} lines via {model} — compiling WASM…"
                ));
                self.log(format!("Generated {lines} lines of Rust via {model}"));
            }
            CompileProgressEvent::CompileAttempt {
                attempt,
                max_attempts,
                success,
                duration_ms,
                stderr,
            } => {
                self.live_compile_stage = Some(if success {
                    format!("Compile attempt {attempt}/{max_attempts} passed — validating…")
                } else {
                    format!("Compile attempt {attempt}/{max_attempts} failed — repairing…")
                });
                if !success {
                    self.compiler_output_open = true;
                }
                self.live_compile_attempts.push(CompileAttemptLog {
                    attempt,
                    phase: "compile".into(),
                    duration_ms,
                    success,
                    stderr,
                    code_snapshot: self.source_code.clone(),
                });
                self.log(format!(
                    "Compile attempt {attempt}/{max_attempts}: {} ({duration_ms}ms)",
                    if success { "OK" } else { "FAILED" }
                ));
            }
            CompileProgressEvent::ValidationAttempt {
                attempt,
                max_attempts,
                success,
                detail,
            } => {
                self.live_compile_stage = Some(if success {
                    format!("Validation {attempt}/{max_attempts} passed")
                } else {
                    format!("Validation {attempt}/{max_attempts} failed — repairing…")
                });
                if !success {
                    self.compiler_output_open = true;
                }
                self.live_compile_attempts.push(CompileAttemptLog {
                    attempt,
                    phase: "validate".into(),
                    duration_ms: 0,
                    success,
                    stderr: detail.clone(),
                    code_snapshot: self.source_code.clone(),
                });
                self.log(format!(
                    "Validation {attempt}/{max_attempts}: {}",
                    if success { "OK" } else { &detail }
                ));
            }
            CompileProgressEvent::LlmFix {
                phase,
                attempt,
                code,
            } => {
                self.source_code = code;
                self.live_compile_stage = Some(format!(
                    "Applied LLM {phase} fix (attempt {attempt}) — recompiling…"
                ));
                self.live_compile_attempts.push(CompileAttemptLog {
                    attempt,
                    phase: format!("llm_fix:{phase}"),
                    duration_ms: 0,
                    success: true,
                    stderr: String::new(),
                    code_snapshot: self.source_code.clone(),
                });
                self.log(format!("Applied LLM {phase} fix (attempt {attempt})"));
            }
            CompileProgressEvent::Stage { detail } => {
                self.live_compile_stage = Some(detail.clone());
                self.log(detail);
            }
        }
    }

    pub(crate) fn copy_to_clipboard(&mut self, text: String, notice: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.status = notice.into();
        self.status_kind = StatusKind::Success;
        self.log(notice);
        cx.notify();
    }

    pub(crate) fn delete_cache_entry(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if !optimus_router::is_valid_layout_id(id) {
            self.status = "Invalid layout id".into();
            self.status_kind = StatusKind::Error;
            self.log(format!("Refusing to delete invalid layout id {id:?}"));
            cx.notify();
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(self.cache_dir.join(id)) {
            if error.kind() != std::io::ErrorKind::NotFound {
                self.status = "Delete cache entry failed".into();
                self.status_kind = StatusKind::Error;
                self.log(format!(
                    "ERROR: failed removing cache dir for {id}: {error}"
                ));
                self.refresh_cache();
                cx.notify();
                return;
            }
        }
        if let Err(error) = std::fs::remove_file(self.cache_dir.join(format!("{id}.wasm"))) {
            if error.kind() != std::io::ErrorKind::NotFound {
                self.status = "Delete cache entry failed".into();
                self.status_kind = StatusKind::Error;
                self.log(format!(
                    "ERROR: failed removing wasm file for {id}: {error}"
                ));
                self.refresh_cache();
                cx.notify();
                return;
            }
        }
        if self.layout_id == id {
            self.is_cached = false;
        }
        self.log(format!("Deleted cached layout {}", short_id(id)));
        self.refresh_cache();
        cx.notify();
    }

    fn config_from_settings_inputs(&self, cx: &Context<Self>) -> OptimusConfig {
        let mut config = load_base_config();
        let api_key = self.api_key_input.read(cx).value().to_string();
        let base_url = self.base_url_input.read(cx).value().to_string();
        let model = self.model_input.read(cx).value().to_string();
        let max_tokens = clamp_tokens(&self.max_tokens_input.read(cx).value());
        let temperature = clamp_temperature(&self.temperature_input.read(cx).value());

        let trimmed_key = api_key.trim().to_string();
        if !trimmed_key.is_empty() {
            config.llm.api_key = Some(trimmed_key);
            config.llm.provider_enabled = true;
        }
        if !base_url.trim().is_empty() {
            config.llm.base_url = base_url.trim().to_string();
        }
        if !model.trim().is_empty() {
            config.llm.model = model.trim().to_string();
        }
        config.llm.max_tokens_per_call = max_tokens;
        config.llm.temperature = temperature;
        config
    }

    pub(crate) fn save_settings(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let temperature = clamp_temperature(&self.temperature_input.read(cx).value());
        let payload = serde_json::json!({
            "api_key": self.api_key_input.read(cx).value().to_string(),
            "base_url": self.base_url_input.read(cx).value().to_string(),
            "model": self.model_input.read(cx).value().to_string(),
            "max_tokens": clamp_tokens(&self.max_tokens_input.read(cx).value()),
            "temperature": temperature,
        });
        let path = self.cache_dir.join("config.json");
        match std::fs::write(
            &path,
            serde_json::to_string_pretty(&payload).unwrap_or_default(),
        ) {
            Ok(()) => {
                self.config = load_config(&self.cache_dir);
                self.provider_label = provider_summary(&self.config);
                self.connection_test_status = None;
                self.status = "LLM settings saved".into();
                self.status_kind = StatusKind::Success;
                self.log(format!("Saved {}", path.display()));
            }
            Err(error) => {
                self.status = "Saving settings failed".into();
                self.status_kind = StatusKind::Error;
                self.log(format!("ERROR: {error}"));
            }
        }
        cx.notify();
    }

    pub(crate) fn run_test_connection(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let temp_config = self.config_from_settings_inputs(cx);
        self.busy = true;
        self.connection_test_status = None;
        self.status = "Testing LLM connection…".into();
        self.status_kind = StatusKind::Busy;
        self.log(format!(
            "Testing connection to {} ({})",
            temp_config.llm.base_url, temp_config.llm.model
        ));
        cx.notify();

        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { test_connection(&temp_config) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.busy = false;
                match result {
                    Ok(info) => {
                        let summary = format!(
                            "Connected to {} ({}ms): {}",
                            info.model, info.latency_ms, info.reply_preview
                        );
                        app.connection_test_status = Some(Ok(summary.clone()));
                        app.status = format!("LLM connected ({}ms)", info.latency_ms);
                        app.status_kind = StatusKind::Success;
                        app.log(summary);
                    }
                    Err(error) => {
                        app.connection_test_status = Some(Err(error.clone()));
                        app.status = "LLM connection test failed".into();
                        app.status_kind = StatusKind::Error;
                        app.log(format!("ERROR: LLM connection test failed: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn apply_settings_preset(
        &mut self,
        base_url: &str,
        model: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let base_url = base_url.to_string();
        let model = model.to_string();
        self.base_url_input.update(cx, |state, cx| {
            state.set_value(base_url.clone(), window, cx);
        });
        self.model_input.update(cx, |state, cx| {
            state.set_value(model.clone(), window, cx);
        });
        self.connection_test_status = None;
        self.status = format!("Preset applied ({model})");
        self.status_kind = StatusKind::Idle;
        self.log(format!("Applied settings preset: {model} @ {base_url}"));
        cx.notify();
    }

    pub(crate) fn log(&mut self, message: impl Into<String>) {
        self.logs.push(message.into());
        if self.logs.len() > 500 {
            self.logs.drain(0..self.logs.len() - 500);
        }
    }

    fn schema_text(&self, cx: &Context<Self>) -> String {
        self.schema_input.read(cx).value().to_string()
    }

    pub(crate) fn pretty_format_schema(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.schema_text(cx);
        match pretty_json(&raw) {
            Ok(formatted) => {
                self.schema_input.update(cx, |state, cx| {
                    state.set_value(formatted, window, cx);
                });
                self.status = "Formatted schema JSON".into();
                self.status_kind = StatusKind::Success;
                self.log("Pretty-formatted extraction schema");
            }
            Err(err) => {
                self.schema_error = Some(err.clone());
                self.status = "Schema JSON invalid".into();
                self.status_kind = StatusKind::Error;
                self.log(format!("ERROR: {err}"));
            }
        }
        cx.notify();
    }

    pub(crate) fn use_heuristic_fallback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.spans.is_empty() {
            return;
        }
        let raw = discover_schema_from_spans(&self.spans);
        let formatted = pretty_json(&raw).unwrap_or(raw);
        self.schema_input.update(cx, |state, cx| {
            state.set_value(formatted, window, cx);
        });
        self.schema_source = "Heuristic".into();
        self.schema_error = None;
        self.status = "Using heuristic schema fallback".into();
        self.status_kind = StatusKind::Warning;
        self.log("Applied heuristic schema fallback");
        cx.notify();
    }

    pub(crate) fn open_pdf(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.confirm_clear_cache = false;
        self.busy = true;
        self.status = "Choose a PDF…".into();
        self.status_kind = StatusKind::Busy;
        self.log("Opening file picker");
        cx.notify();

        let cache_dir = self.cache_dir.clone();
        let config = self.config.clone();
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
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
                    app.status_kind = StatusKind::Idle;
                    app.log("File picker cancelled");
                    cx.notify();
                });
                return;
            };

            let result = cx
                .background_spawn(async move { ingest(path, &cache_dir, &config) })
                .await;
            let _ = this.update_in(cx, |app, window, cx| app.apply_ingest(result, window, cx));
        }));
    }

    pub(crate) fn load_document(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.confirm_clear_cache = false;
        self.busy = true;
        self.status = format!("Loading {}…", path.display());
        self.status_kind = StatusKind::Busy;
        self.log(format!("Opening {}", path.display()));
        cx.notify();

        let cache_dir = self.cache_dir.clone();
        let config = self.config.clone();
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { ingest(path, &cache_dir, &config) })
                .await;
            let _ = this.update_in(cx, |app, window, cx| app.apply_ingest(result, window, cx));
        }));
    }

    fn apply_ingest(
        &mut self,
        result: Result<IngestOutcome, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        match result {
            Ok(outcome) => {
                self.status = format!(
                    "Loaded {} spans · {}",
                    outcome.spans.len(),
                    short_id(&outcome.layout_id)
                );
                self.status_kind = StatusKind::Success;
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

                // Clear stale per-document state.
                self.record = None;
                self.batch_results.clear();
                self.selected_batch_index = None;
                self.schema_error = None;
                self.schema_history.clear();
                self.schema_variation_counter = 0;
                self.schema_history_open = false;
                self.compile_report = None;
                self.source_code.clear();
                self.live_compile_attempts.clear();
                self.selected_compile_attempt = None;
                self.live_compile_stage = None;
                self.compiler_output_open = false;
                self.preview_page = 1;
                self.preview_span = None;

                self.schema_input.update(cx, |state, cx| {
                    state.set_value(outcome.preview_schema.clone(), window, cx);
                });

                if let Some(details) = outcome.cached_details {
                    self.schema_source = "Cached".into();
                    self.source_code = details.source_code.clone();
                    self.compile_report = Some(details.to_compile_report());
                    self.log("Loaded cached schema, Rust source, and manifest");
                } else {
                    self.schema_source = "Heuristic preview".into();
                }
            }
            Err(error) => {
                self.status = "Ingest failed".into();
                self.status_kind = StatusKind::Error;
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

    pub(crate) fn export_csv(&mut self, cx: &mut Context<Self>) {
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
        self.busy = true;
        self.status = format!("Exporting {default_name}…");
        self.status_kind = StatusKind::Busy;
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
                    app.busy = false;
                    app.status = "CSV export cancelled".into();
                    app.status_kind = StatusKind::Idle;
                    app.log("CSV export cancelled");
                    cx.notify();
                });
                return;
            };
            let result = std::fs::write(&path, csv);
            let _ = this.update(cx, |app, cx| {
                app.busy = false;
                match result {
                    Ok(()) => {
                        app.status = format!("Exported {}", path.display());
                        app.status_kind = StatusKind::Success;
                        app.log(format!("Wrote {}", path.display()));
                    }
                    Err(error) => {
                        app.status = "CSV export failed".into();
                        app.status_kind = StatusKind::Error;
                        app.log(format!("ERROR: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn open_batch(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.confirm_clear_cache = false;
        self.busy = true;
        self.status = "Choose PDFs for batch extraction…".into();
        self.status_kind = StatusKind::Busy;
        self.log("Opening batch file picker");
        cx.notify();

        let cache_dir = self.cache_dir.clone();
        let config = self.config.clone();
        let custom_prompt = self.schema_prompt_input.read(cx).value().to_string();
        let host = Arc::clone(&self.wasm_host);
        let history = Arc::clone(&self.llm_history);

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
                    app.status_kind = StatusKind::Idle;
                    app.log("Batch file picker cancelled");
                    cx.notify();
                });
                return;
            };

            let (llm_tx, mut llm_rx) = tokio::sync::mpsc::unbounded_channel::<LlmCallRecord>();
            let this_llm = this.clone();
            let llm_watcher = cx.spawn(async move |cx| {
                while let Some(rec) = llm_rx.recv().await {
                    let _ = this_llm.update(cx, |app, cx| {
                        app.push_live_llm_call(rec);
                        cx.notify();
                    });
                }
            });

            let results = cx
                .background_spawn(async move {
                    run_batch(
                        paths,
                        &cache_dir,
                        &config,
                        Some(custom_prompt.as_str()),
                        &host,
                        Some(history.as_ref()),
                        Some(&llm_tx),
                    )
                })
                .await;
            llm_watcher.await;

            let _ = this.update(cx, |app, cx| {
                app.busy = false;
                let ok = results.iter().filter(|entry| entry.success).count();
                app.status = format!("Batch complete: {ok}/{} succeeded", results.len());
                app.status_kind = if ok == results.len() {
                    StatusKind::Success
                } else if ok > 0 {
                    StatusKind::Warning
                } else {
                    StatusKind::Error
                };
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
                app.path = None;
                app.spans.clear();
                app.grid.clear();
                app.flat_graph.clear();
                app.layout_id.clear();
                app.is_cached = false;
                app.classification = None;
                app.quality = None;
                app.record = None;
                app.source_code.clear();
                app.compile_report = None;
                app.live_compile_attempts.clear();
                app.selected_compile_attempt = None;
                app.compiler_output_open = false;
                app.schema_history.clear();
                app.schema_variation_counter = 0;
                app.selected_batch_index = None;
                app.batch_results = results;
                app.active_tab = 0;
                app.sync_llm_calls();
                app.refresh_cache();
                cx.notify();
            });
        }));
    }

    pub(crate) fn infer_schema(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_schema_inference(false, window, cx);
    }

    pub(crate) fn infer_schema_variant(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_schema_inference(true, window, cx);
    }

    fn run_schema_inference(
        &mut self,
        explore_alternative: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.spans.is_empty() {
            if self.spans.is_empty() {
                self.log("No spans loaded: open a PDF first");
                cx.notify();
            }
            return;
        }
        let prev_schema = self.schema_text(cx);
        let variation_nonce = if explore_alternative {
            self.schema_variation_counter = self.schema_variation_counter.saturating_add(1);
            self.schema_variation_counter
        } else {
            0
        };
        let previous_schema = explore_alternative.then(|| prev_schema.clone());

        self.confirm_clear_cache = false;
        self.schema_error = None;
        self.busy = true;
        self.status = if explore_alternative {
            "Exploring alternative schema…".into()
        } else {
            "Inferring schema…".into()
        };
        self.status_kind = StatusKind::Busy;
        self.log(if explore_alternative {
            format!("Running alternative schema inference (variation #{variation_nonce})")
        } else {
            "Running schema inference".to_string()
        });
        cx.notify();

        let spans = self.spans.clone();
        let grid = self.grid.clone();
        let custom_prompt = self.schema_prompt_input.read(cx).value().to_string();
        let config = self.config.clone();
        let history = Arc::clone(&self.llm_history);

        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let (llm_tx, mut llm_rx) = tokio::sync::mpsc::unbounded_channel::<LlmCallRecord>();
            let this_llm = this.clone();
            let llm_watcher = cx.spawn(async move |cx| {
                while let Some(rec) = llm_rx.recv().await {
                    let _ = this_llm.update(cx, |app, cx| {
                        app.push_live_llm_call(rec);
                        cx.notify();
                    });
                }
            });

            let result = cx
                .background_spawn(async move {
                    infer_schema_with_options(
                        &spans,
                        &grid,
                        Some(custom_prompt.as_str()),
                        previous_schema.as_deref(),
                        explore_alternative,
                        variation_nonce,
                        &config,
                        Some(history.as_ref()),
                        Some(&llm_tx),
                    )
                })
                .await;
            llm_watcher.await;

            let _ = this.update_in(cx, |app, window, cx| {
                app.busy = false;
                app.sync_llm_calls();
                match result {
                    Ok(outcome) => {
                        let diff_summary = schema_diff_summary(&prev_schema, &outcome.schema);
                        let index = app.schema_history.first().map(|a| a.index + 1).unwrap_or(1);
                        let mode_label = if outcome.is_variant {
                            "Alternative".to_string()
                        } else {
                            "Standard".to_string()
                        };
                        let tokens_summary =
                            if outcome.input_tokens == 0 && outcome.output_tokens == 0 {
                                "—".to_string()
                            } else {
                                format!(
                                    "{} in / {} out",
                                    outcome.input_tokens, outcome.output_tokens
                                )
                            };
                        app.schema_history.insert(
                            0,
                            SchemaAttempt {
                                index,
                                source_label: outcome.source_label.clone(),
                                mode_label,
                                temperature: outcome.temperature_used,
                                schema: outcome.schema.clone(),
                                diff_summary: diff_summary.clone(),
                                cost_cents: outcome.cost_cents,
                                tokens_summary,
                            },
                        );
                        app.schema_history.truncate(25);

                        app.schema_error = None;
                        app.schema_source = outcome.source_label.clone();
                        app.status = format!("Schema inferred ({})", outcome.source_label);
                        app.status_kind = StatusKind::Success;
                        app.schema_input.update(cx, |state, cx| {
                            state.set_value(outcome.schema.clone(), window, cx);
                        });
                        app.log(format!(
                            "Schema inferred via {} ({} cents · {})",
                            outcome.source_label, outcome.cost_cents, diff_summary
                        ));
                    }
                    Err(error) => {
                        app.schema_error = Some(error.clone());
                        app.status = "LLM schema inference failed".into();
                        app.status_kind = StatusKind::Error;
                        app.log(format!("ERROR: LLM schema inference failed: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn apply_schema_from_history(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(attempt) = self
            .schema_history
            .iter()
            .find(|item| item.index == index)
            .cloned()
        else {
            return;
        };
        self.schema_input.update(cx, |state, cx| {
            state.set_value(attempt.schema.clone(), window, cx);
        });
        self.schema_error = None;
        self.schema_source = attempt.source_label.clone();
        self.status = format!(
            "Restored schema #{} ({})",
            attempt.index, attempt.mode_label
        );
        self.status_kind = StatusKind::Success;
        self.log(format!(
            "Restored schema #{} ({})",
            attempt.index, attempt.diff_summary
        ));
        cx.notify();
    }

    pub(crate) fn compile(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.spans.is_empty() || self.layout_id.is_empty() {
            if self.spans.is_empty() {
                self.log("No spans loaded: open a PDF first");
                cx.notify();
            }
            return;
        }
        let schema = self.schema_text(cx);
        match serde_json::from_str::<serde_json::Value>(&schema) {
            Ok(serde_json::Value::Object(ref map)) if !map.is_empty() => {}
            Ok(serde_json::Value::Object(_)) => {
                let err = "Schema JSON object must contain at least one field".to_string();
                self.schema_error = Some(err.clone());
                self.status = "Schema JSON invalid".into();
                self.status_kind = StatusKind::Error;
                self.log(format!("ERROR: {err}"));
                cx.notify();
                return;
            }
            Ok(_) => {
                let err = "Schema must be a JSON object (e.g. {\"field\": \"string\"})".to_string();
                self.schema_error = Some(err.clone());
                self.status = "Schema JSON invalid".into();
                self.status_kind = StatusKind::Error;
                self.log(format!("ERROR: {err}"));
                cx.notify();
                return;
            }
            Err(error) => {
                let err = format!("Invalid schema JSON: {error}");
                self.schema_error = Some(err.clone());
                self.status = "Schema JSON invalid".into();
                self.status_kind = StatusKind::Error;
                self.log(format!("ERROR: {err}"));
                cx.notify();
                return;
            }
        }

        self.confirm_clear_cache = false;
        self.schema_error = None;
        self.busy = true;
        self.active_tab = 1;
        self.selected_compile_attempt = None;
        self.compiler_output_open = false;
        self.live_compile_stage = Some(if self.config.llm.provider_enabled {
            format!(
                "Generating Rust extractor via {} (falls back to offline template if the LLM times out)…",
                self.config.llm.model
            )
        } else {
            "Generating Rust extractor with the offline template…".into()
        });
        self.status = "Compiling extraction module…".into();
        self.status_kind = StatusKind::Busy;
        self.live_compile_attempts.clear();
        self.compile_report = None;
        self.log(format!("Compiling layout {}", short_id(&self.layout_id)));
        cx.notify();

        let spans = self.spans.clone();
        let flat_graph = self.flat_graph.clone();
        let layout_id = self.layout_id.clone();
        let cache_dir = self.cache_dir.clone();
        let config = self.config.clone();
        let history = Arc::clone(&self.llm_history);

        self.task = Some(cx.spawn(async move |this, cx| {
            let (llm_tx, mut llm_rx) = tokio::sync::mpsc::unbounded_channel::<LlmCallRecord>();
            let (prog_tx, mut prog_rx) =
                tokio::sync::mpsc::unbounded_channel::<CompileProgressEvent>();

            let this_prog = this.clone();
            let prog_watcher = cx.spawn(async move |cx| {
                while let Some(ev) = prog_rx.recv().await {
                    let _ = this_prog.update(cx, |app, cx| {
                        app.apply_compile_progress(ev);
                        cx.notify();
                    });
                }
            });
            let this_llm = this.clone();
            let llm_watcher = cx.spawn(async move |cx| {
                while let Some(rec) = llm_rx.recv().await {
                    let _ = this_llm.update(cx, |app, cx| {
                        app.push_live_llm_call(rec);
                        cx.notify();
                    });
                }
            });

            let outcome: CompileOutcome = cx
                .background_spawn(async move {
                    compile(
                        &spans,
                        &flat_graph,
                        &layout_id,
                        &schema,
                        &cache_dir,
                        &config,
                        Some(history.as_ref()),
                        Some(&llm_tx),
                        Some(&prog_tx),
                    )
                })
                .await;
            prog_watcher.await;
            llm_watcher.await;

            let _ = this.update(cx, |app, cx| {
                app.busy = false;
                app.live_compile_stage = None;
                app.live_compile_attempts.clear();
                app.sync_llm_calls();
                app.source_code = outcome.source_code;
                let report = outcome.report;
                if report.succeeded {
                    app.is_cached = true;
                    app.refresh_cache();
                    app.status = format!(
                        "Compiled {} ({} attempts)",
                        format_bytes(report.size_bytes),
                        report.compile_attempts
                    );
                    app.status_kind = StatusKind::Success;
                    app.log(format!(
                        "Compiled {} · compile {} · validate {} · fixes {} · {} cents",
                        format_bytes(report.size_bytes),
                        report.compile_attempts,
                        report.extraction_attempts,
                        report.llm_fix_count,
                        report.cost_cents
                    ));
                } else {
                    app.is_cached = false;
                    app.refresh_cache();
                    app.status = "Compile failed".into();
                    app.status_kind = StatusKind::Error;
                    if let Some(ref err) = report.error {
                        app.log(format!("ERROR: {err}"));
                    }
                    app.active_tab = 1;
                    app.compiler_output_open = true;
                }
                app.compile_report = Some(report);
                cx.notify();
            });
        }));
    }

    pub(crate) fn save_source_code(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if self.source_code.trim().is_empty() {
            self.log("No generated Rust source code to save");
            cx.notify();
            return;
        }
        let stem = self
            .path
            .as_deref()
            .and_then(|path| path.file_stem())
            .and_then(|stem| stem.to_str())
            .or_else(|| {
                self.selected_batch_index
                    .and_then(|idx| self.batch_results.get(idx))
                    .and_then(|entry| Path::new(&entry.file).file_stem())
                    .and_then(|stem| stem.to_str())
            })
            .unwrap_or("optimus");
        let default_name = format!("{stem}-extractor.rs");
        let start_dir = self
            .path
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf);
        let code = self.source_code.clone();

        self.busy = true;
        self.status = format!("Saving {default_name}…");
        self.status_kind = StatusKind::Busy;
        self.log(format!("Exporting Rust source as {default_name}"));
        cx.notify();

        self.task = Some(cx.spawn(async move |this, cx| {
            let picked = cx
                .background_spawn(async move {
                    let mut dialog = rfd::FileDialog::new()
                        .add_filter("Rust Source", &["rs"])
                        .set_file_name(default_name.as_str());
                    if let Some(dir) = start_dir {
                        dialog = dialog.set_directory(dir);
                    }
                    dialog.save_file()
                })
                .await;
            let Some(path) = picked else {
                let _ = this.update(cx, |app, cx| {
                    app.busy = false;
                    app.status = "Rust export cancelled".into();
                    app.status_kind = StatusKind::Idle;
                    app.log("Rust source export cancelled");
                    cx.notify();
                });
                return;
            };
            let result = std::fs::write(&path, code);
            let _ = this.update(cx, |app, cx| {
                app.busy = false;
                match result {
                    Ok(()) => {
                        app.status = format!("Saved {}", path.display());
                        app.status_kind = StatusKind::Success;
                        app.log(format!("Wrote {}", path.display()));
                    }
                    Err(error) => {
                        app.status = "Saving Rust source failed".into();
                        app.status_kind = StatusKind::Error;
                        app.log(format!("ERROR: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn extract(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.layout_id.is_empty() {
            self.log("Compile a module first");
            cx.notify();
            return;
        }
        self.confirm_clear_cache = false;
        self.busy = true;
        self.status = "Extracting…".into();
        self.status_kind = StatusKind::Busy;
        self.log("Running cached extraction module");
        cx.notify();

        let layout_id = self.layout_id.clone();
        let cache_dir = self.cache_dir.clone();
        let flat_graph = self.flat_graph.clone();
        let spans = self.spans.clone();
        let schema = self.schema_text(cx);
        let host = Arc::clone(&self.wasm_host);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    extract(
                        &layout_id,
                        &cache_dir,
                        &host,
                        &flat_graph,
                        Some(&schema),
                        Some(&spans),
                    )
                })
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
                        app.status_kind = StatusKind::Success;
                        app.log(format!(
                            "Extraction complete: {}",
                            serde_json::to_string(&record).unwrap_or_default()
                        ));
                        app.record = Some(record);
                        app.batch_results.clear();
                        app.selected_batch_index = None;
                        app.active_tab = 0;
                    }
                    Err(error) => {
                        app.status = "Extraction failed".into();
                        app.status_kind = StatusKind::Error;
                        app.log(format!("ERROR: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn clear_cache(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.confirm_clear_cache = false;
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
                self.status_kind = StatusKind::Success;
                self.log(format!("Cleared {}", self.cache_dir.display()));
            }
            Err(error) => {
                self.status = "Clear cache failed".into();
                self.status_kind = StatusKind::Error;
                self.log(format!("ERROR: {error}"));
            }
        }
        cx.notify();
    }
}

impl Render for OptimusApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(path) = self.pending_open.take() {
            self.load_document(path, window, cx);
        }
        if self.settings_open {
            return self.render_settings(cx);
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_header(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_left_rail(cx))
                    .child(self.render_workspace(cx)),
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
        short_id(&ingested.layout_id),
        ingested.classification.pdf_type,
        ingested.is_cached
    );

    let schema = match infer_schema(&ingested.spans, &ingested.grid, None, &config, None, None) {
        Ok(outcome) => outcome,
        Err(err) => {
            eprintln!("LLM schema discovery failed ({err}); falling back to heuristic");
            pipeline::SchemaOutcome {
                schema: discover_schema_from_spans(&ingested.spans),
                source_label: "Heuristic".into(),
                cost_cents: 0,
                input_tokens: 0,
                output_tokens: 0,
                temperature_used: None,
                is_variant: false,
            }
        }
    };
    eprintln!("schema ({}): {}", schema.source_label, schema.schema);

    let compiled = compile(
        &ingested.spans,
        &ingested.flat_graph,
        &ingested.layout_id,
        &schema.schema,
        &cache_dir,
        &config,
        None,
        None,
        None,
    );
    if !compiled.report.succeeded {
        return Err(compiled
            .report
            .error
            .unwrap_or_else(|| "compile failed".into()));
    }
    eprintln!(
        "compile: {} bytes, {} attempts, {} cents",
        compiled.report.size_bytes, compiled.report.compile_attempts, compiled.report.cost_cents
    );

    let host = WasmHost::new();
    let record = extract(
        &ingested.layout_id,
        &cache_dir,
        &host,
        &ingested.flat_graph,
        Some(&schema.schema),
        Some(&ingested.spans),
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&record).unwrap_or_default()
    );

    let _ = std::fs::remove_dir_all(&cache_dir);
    Ok(())
}

/// Initializes tracing on stderr. The desktop app previously never installed
/// a subscriber, so every `#[tracing::instrument]` pipeline log was silently
/// dropped and `RUST_LOG` had no effect. Logs go to stderr, never stdout
/// (the `--self-test` JSON record is printed to stdout).
fn init_tracing() {
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".to_string());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}

fn main() {
    init_tracing();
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

    // Warn (instead of silently ignoring) on unknown flags and on a startup
    // path that is not an existing file; both used to vanish into a bare GUI.
    let mut startup_path: Option<PathBuf> = None;
    for arg in args.iter().skip(1) {
        if arg.starts_with('-') {
            eprintln!("warning: ignoring unknown argument {arg:?}");
        } else if startup_path.is_none() {
            let path = PathBuf::from(arg);
            if path.is_file() {
                startup_path = Some(path);
            } else {
                eprintln!("warning: ignoring startup path {arg:?}: not an existing file");
            }
        }
    }

    // Run the GUI on a thread with a large stack: GPUI's debug-build render
    // frames overflow the default 1 MB main-thread stack on Windows
    // (`thread 'main' has overflowed its stack` at launch), while release
    // builds happen to fit. `make dev-ui` (debug) must not crash on open.
    let gui = std::thread::Builder::new()
        .name("optimus-gui".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || run_gui(startup_path));
    match gui {
        Ok(handle) => {
            if handle.join().is_err() {
                eprintln!("Optimus GUI thread panicked");
                std::process::exit(1);
            }
        }
        Err(error) => {
            eprintln!("failed to start GUI thread: {error}");
            std::process::exit(1);
        }
    }
}

fn run_gui(startup_path: Option<PathBuf>) {
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("Optimus — PDF → WASM Extraction Studio".into()),
            ..Default::default()
        }),
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(100.), px(80.)),
            size(px(1360.), px(880.)),
        ))),
        ..Default::default()
    };

    application().with_assets(assets::Assets).run(|cx| {
        init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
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
