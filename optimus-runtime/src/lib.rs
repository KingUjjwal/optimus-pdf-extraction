use anyhow::{anyhow, Result};
use arrow::array::{ArrayRef, StringBuilder};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use wasmtime::*;

/// Generic record resulting from PDF extraction. Scalar fields are JSON strings;
/// array fields (e.g. `transactions`) are JSON arrays of objects.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedRecord {
    #[serde(flatten)]
    pub fields: HashMap<String, serde_json::Value>,
}

/// Parse the guest's JSON output into a record plus a per-field confidence map
/// (`"exact"` | `"heuristic"` | `"fuzzy"`). The guest optionally emits a
/// `_confidence` sibling object; when absent the map is empty.
pub fn parse_extracted_with_confidence(
    output_json: &str,
) -> Result<(ExtractedRecord, HashMap<String, String>)> {
    let mut value: serde_json::Value = serde_json::from_str(output_json)?;
    let mut confidence = HashMap::new();
    if let Some(obj) = value.as_object_mut() {
        if let Some(conf) = obj.remove("_confidence") {
            if let Some(conf_obj) = conf.as_object() {
                for (k, v) in conf_obj {
                    if let Some(s) = v.as_str() {
                        confidence.insert(k.clone(), s.to_string());
                    }
                }
            }
        }
    }
    let record: ExtractedRecord = serde_json::from_value(value)?;
    Ok((record, confidence))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureStage {
    Ingestion,
    Routing,
    Compilation,
    Extraction,
}

impl std::fmt::Display for FailureStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FailureStage::Ingestion => write!(f, "Ingestion"),
            FailureStage::Routing => write!(f, "Routing"),
            FailureStage::Compilation => write!(f, "Compilation"),
            FailureStage::Extraction => write!(f, "Extraction"),
        }
    }
}

/// A record of a failed PDF processing attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessFailure {
    pub path: PathBuf,
    pub stage: FailureStage,
    pub error: String,
}

/// Aggregate summary of batch PDF processing results.
#[derive(Debug, Clone)]
pub struct ProcessSummary {
    pub success: usize,
    pub failed: Vec<ProcessFailure>,
    pub records: Vec<ExtractedRecord>,
}

/// Per-file batch result: source path plus either an extracted record or a
/// failure tagged with the pipeline stage it occurred in.
type ProcessResult = (PathBuf, Result<ExtractedRecord, (FailureStage, String)>);

impl ProcessSummary {
    #[tracing::instrument(skip(self))]
    pub fn total(&self) -> usize {
        self.success + self.failed.len()
    }
}

/// A compiled module plus a hash of the bytes it was built from, so a recompile
/// (e.g. after a schema edit) invalidates the cached module automatically.
struct CachedModule {
    hash: blake3::Hash,
    module: Module,
}

/// Wasmtime-based WASM execution host with module pre-compilation cache.
pub struct WasmHost {
    engine: Engine,
    module_cache: Arc<parking_lot::RwLock<HashMap<String, CachedModule>>>,
}

/// Process-wide host shared by the batch/streaming entry points, so the
/// compiled-module cache and the Cranelift `Engine` survive across calls
/// instead of being rebuilt (cold) for every batch.
fn shared_host() -> &'static WasmHost {
    static HOST: OnceLock<WasmHost> = OnceLock::new();
    HOST.get_or_init(WasmHost::new)
}

impl Default for WasmHost {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmHost {
    /// Initializes and configures the embedded Wasmtime dynamic engine with module pre-compilation cache.
    #[tracing::instrument]
    pub fn new() -> Self {
        let mut config = Config::new();
        config.cranelift_opt_level(OptLevel::Speed);
        // Reserve up to 100MB per linear memory (replaces the removed
        // `static_memory_maximum_size`); growth is bounded by the reservation.
        config.memory_reservation(100 * 1024 * 1024);
        config.consume_fuel(true);
        let engine = Engine::new(&config).unwrap();
        Self {
            engine,
            module_cache: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        }
    }

    /// Executes zero-copy extraction logic with module pre-compilation caching.
    #[tracing::instrument(skip(self, wasm_bytes, flat_graph), fields(layout_id = %layout_id))]
    pub fn execute_extraction(
        &self,
        layout_id: &str,
        wasm_bytes: &[u8],
        flat_graph: &str,
    ) -> Result<String> {
        // Key the cache on the *content* of the module, not just the layout id:
        // the same layout can be recompiled with a different schema, and a
        // stale in-memory module would otherwise be served forever.
        let hash = blake3::hash(wasm_bytes);
        let cached = {
            let cache = self.module_cache.read();
            cache
                .get(layout_id)
                .filter(|c| c.hash == hash)
                .map(|c| c.module.clone())
        };
        if let Some(module) = cached {
            return Self::run_module(&self.engine, &module, flat_graph);
        }

        let module = Module::new(&self.engine, wasm_bytes)?;
        let result = Self::run_module(&self.engine, &module, flat_graph)?;
        self.module_cache
            .write()
            .insert(layout_id.to_string(), CachedModule { hash, module });
        Ok(result)
    }

    /// Pre-compile a WASM module and store it in the cache without executing.
    #[tracing::instrument(skip(self, wasm_bytes), fields(layout_id = %layout_id))]
    pub fn precompile(&self, layout_id: &str, wasm_bytes: &[u8]) -> Result<()> {
        let module = Module::new(&self.engine, wasm_bytes)?;
        let hash = blake3::hash(wasm_bytes);
        self.module_cache
            .write()
            .insert(layout_id.to_string(), CachedModule { hash, module });
        Ok(())
    }

    /// Drop a compiled module from the cache (e.g. after clearing a layout).
    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn invalidate(&self, layout_id: &str) {
        self.module_cache.write().remove(layout_id);
    }

    /// Check if a layout is already cached.
    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn is_cached(&self, layout_id: &str) -> bool {
        self.module_cache.read().contains_key(layout_id)
    }

    /// Core WASM execution against a pre-compiled Module.
    fn run_module(engine: &Engine, module: &Module, flat_graph: &str) -> Result<String> {
        let mut store = Store::new(engine, ());
        // Fuel cap: 1e9 instructions is generous headroom for large documents
        // while still bounding runaway guest code.
        store.set_fuel(1_000_000_000u64)?;
        let linker = Linker::new(engine);
        let instance = linker.instantiate(&mut store, module)?;

        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| anyhow!("Failed to export memory from WASM guest"))?;

        let alloc_fn = instance.get_typed_func::<u32, u32>(&mut store, "alloc")?;
        let extract_fn = instance.get_typed_func::<(u32, u32), u32>(&mut store, "extract")?;
        let free_buf_fn = instance.get_typed_func::<(u32, u32), ()>(&mut store, "free_buf")?;

        let graph_bytes = flat_graph.as_bytes();
        let graph_len =
            u32::try_from(graph_bytes.len()).map_err(|_| anyhow!("flat graph exceeds 4 GiB"))?;

        let guest_ptr = alloc_fn.call(&mut store, graph_len)?;
        memory.write(&mut store, guest_ptr as usize, graph_bytes)?;

        let result_ptr = extract_fn.call(&mut store, (guest_ptr, graph_len))?;

        if result_ptr == 0 {
            let _ = free_buf_fn.call(&mut store, (guest_ptr, graph_len));
            return Err(anyhow!("WASM extract returned a null pointer"));
        }

        let mut len_buf = [0u8; 4];
        memory.read(&store, result_ptr as usize, &mut len_buf)?;
        let result_len = u32::from_le_bytes(len_buf);

        if result_len > 10 * 1024 * 1024 {
            let _ = free_buf_fn.call(&mut store, (guest_ptr, graph_len));
            return Err(anyhow!(
                "WASM result length {} exceeds 10MB limit",
                result_len
            ));
        }

        // `result_ptr` is guest-controlled; `result_ptr + 4` can overflow u32.
        let data_start = (result_ptr as usize)
            .checked_add(4)
            .ok_or_else(|| anyhow!("result pointer overflow"))?;
        let mut result_bytes = vec![0u8; result_len as usize];
        memory.read(&store, data_start, &mut result_bytes)?;

        let result_str = String::from_utf8(result_bytes)?;

        // Cleanup is best-effort: a trap here must not discard a valid result.
        let _ = free_buf_fn.call(&mut store, (result_ptr, result_len.saturating_add(4)));
        let _ = free_buf_fn.call(&mut store, (guest_ptr, graph_len));

        Ok(result_str)
    }
}

/// Loads a cached WASM module, repairing a missing file from the sled DB.
///
/// `is_layout_cached` can report a hit from sled when the on-disk `.wasm` was
/// removed (interrupted write, manual cleanup, a bundled cache). Reading only
/// the file then failed the extraction even though the bytes were available.
/// Sled entries must look like WASM (`\\0asm`) — older CLI builds stored a
/// `"cached"` placeholder, which must never be treated as a module.
fn load_cached_wasm(cache_dir: &Path, layout_id: &str) -> Option<Vec<u8>> {
    let wasm_path = cache_dir.join(format!("{}.wasm", layout_id));
    if let Ok(bytes) = std::fs::read(&wasm_path) {
        if bytes.starts_with(b"\0asm") {
            return Some(bytes);
        }
        tracing::warn!("ignoring corrupt cached module {:?}", wasm_path);
    }
    let db = optimus_router::LayoutDb::open(cache_dir).ok()?;
    let bytes = db.lookup(layout_id).ok().flatten()?;
    if !bytes.starts_with(b"\0asm") {
        tracing::warn!(
            "ignoring non-WASM sled entry for layout {} (legacy placeholder)",
            layout_id
        );
        return None;
    }
    if let Err(e) = std::fs::write(&wasm_path, &bytes) {
        tracing::warn!("could not restore {:?} from sled: {}", wasm_path, e);
    }
    Some(bytes)
}

/// Shared extraction pipeline: spans → graph → layout_id → cache/compile → WASM execute → record.
/// Consolidates the 5 duplicate extraction pipelines across CLI, runtime, and Tauri.
pub fn extract_from_spans(
    host: &WasmHost,
    spans: &[optimus_core::TextSpan],
    cache_dir: &Path,
) -> Result<(ExtractedRecord, HashMap<String, String>, String, bool)> {
    extract_from_spans_with_schema(host, spans, cache_dir, None)
}

/// Like `extract_from_spans`, but lets the caller supply an explicit schema for
/// cache-miss compilation (e.g. the schema edited in the desktop UI) instead of
/// always falling back to deterministic inference.
#[tracing::instrument(skip(host, spans, cache_dir, schema), fields(span_count = spans.len()))]
pub fn extract_from_spans_with_schema(
    host: &WasmHost,
    spans: &[optimus_core::TextSpan],
    cache_dir: &Path,
    schema: Option<&str>,
) -> Result<(ExtractedRecord, HashMap<String, String>, String, bool)> {
    let graph = optimus_core::build_spatial_graph(spans);
    let flat_graph = optimus_agent::serialize_flat_graph(&graph);
    let core_spans: Vec<_> = graph.nodes.iter().map(|n| n.span.clone()).collect();
    let layout_id = optimus_router::calculate_layout_id(&core_spans);

    let cache_ready = optimus_router::is_layout_cached(&layout_id, cache_dir)
        && optimus_agent::manifest_cache_current(&layout_id, cache_dir);
    let cached_bytes = if cache_ready {
        load_cached_wasm(cache_dir, &layout_id)
    } else {
        None
    };
    let was_cached = cached_bytes.is_some();

    let wasm_bytes = match cached_bytes {
        Some(bytes) => bytes,
        None => {
            // An explicit, non-empty schema wins; otherwise infer deterministically,
            // computing the document features once and reusing them.
            let effective_schema = match schema.map(str::trim) {
                Some(s) if !s.is_empty() && s != "{}" => s.to_string(),
                _ => {
                    let features = optimus_agent::DocumentFeatures::compute(&core_spans);
                    optimus_agent::discover_schema_from_spans_with_features(&core_spans, &features)
                }
            };
            optimus_agent::compile_extraction_logic(
                &layout_id,
                &graph,
                &effective_schema,
                cache_dir,
            )
            .map_err(|e| anyhow!("compile {}: {}", layout_id, e))?
        }
    };

    let output_json = host.execute_extraction(&layout_id, &wasm_bytes, &flat_graph)?;
    let (record, confidence) = parse_extracted_with_confidence(&output_json)?;

    Ok((record, confidence, layout_id, was_cached))
}

/// Dynamic high-concurrency PDF ingestion and JIT extraction pipeline powered by Rayon.
#[tracing::instrument(level = "info", skip(paths, cache_dir), fields(count = paths.len()))]
pub fn process_pdfs_parallel(paths: &[&Path], cache_dir: &Path) -> Vec<Result<ExtractedRecord>> {
    let summary = process_pdfs_summary(paths, cache_dir);
    let mut results: Vec<Result<ExtractedRecord>> = summary.records.into_iter().map(Ok).collect();
    for failure in summary.failed {
        results.push(Err(anyhow!(
            "[{}] {}",
            failure.path.display(),
            failure.error
        )));
    }
    results
}

/// Streaming pipeline that accepts an Iterator of paths, processes them in parallel using par_bridge,
/// and sends Arrow RecordBatches to a channel in chunks.
#[tracing::instrument(level = "info", skip(paths_iter, cache_dir))]
pub fn process_pdfs_streaming<I>(
    paths_iter: I,
    cache_dir: &Path,
    chunk_size: usize,
) -> std::sync::mpsc::Receiver<Result<RecordBatch>>
where
    I: Iterator<Item = PathBuf> + Send + 'static,
{
    // A zero chunk size made `buffer.len() >= chunk_size` always true, emitting
    // one record per batch; clamp to at least 1.
    let chunk_size = chunk_size.max(1);
    let (tx, rx) = std::sync::mpsc::channel();
    let cache_dir_owned = cache_dir.to_path_buf();

    std::thread::spawn(move || {
        let host = shared_host();
        let cache_dir_arc = Arc::new(cache_dir_owned);

        // Per-file results are forwarded as `Result` so ingestion/extraction
        // failures reach the consumer instead of being silently dropped.
        let (record_tx, record_rx) = std::sync::mpsc::channel::<Result<ExtractedRecord, String>>();

        // Spawn the parallel extraction
        let cache_ref = Arc::clone(&cache_dir_arc);

        rayon::spawn(move || {
            paths_iter
                .par_bridge()
                .for_each_with(record_tx, |tx, path| {
                    let path_ref = path.as_path();
                    let spans = match optimus_core::extract_spans(path_ref) {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = tx.send(Err(format!("[{}] {}", path.display(), e)));
                            return;
                        }
                    };

                    match extract_from_spans(host, &spans, &cache_ref) {
                        Ok((record, _, _, _)) => {
                            let _ = tx.send(Ok(record));
                        }
                        Err(e) => {
                            let _ = tx.send(Err(format!("[{}] {}", path.display(), e)));
                        }
                    }
                });
        });

        // Batch up results and emit Arrow RecordBatches
        let mut buffer = Vec::with_capacity(chunk_size);
        while let Ok(item) = record_rx.recv() {
            match item {
                Ok(record) => {
                    buffer.push(record);
                    if buffer.len() >= chunk_size {
                        match build_arrow_record_batch(&buffer) {
                            Ok(batch) => {
                                if tx.send(Ok(batch)).is_err() {
                                    return; // Receiver dropped
                                }
                            }
                            Err(e) => {
                                if tx.send(Err(anyhow!("arrow batch build: {}", e))).is_err() {
                                    return;
                                }
                            }
                        }
                        buffer.clear();
                    }
                }
                Err(msg) => {
                    if tx.send(Err(anyhow!(msg))).is_err() {
                        return;
                    }
                }
            }
        }

        // Send final chunk
        if !buffer.is_empty() {
            match build_arrow_record_batch(&buffer) {
                Ok(batch) => {
                    let _ = tx.send(Ok(batch));
                }
                Err(e) => {
                    let _ = tx.send(Err(anyhow!("arrow batch build: {}", e)));
                }
            }
        }
    });

    rx
}

/// Processes PDFs with error aggregation into ProcessSummary.
/// Shares a single WasmHost across all Rayon threads for optimal module cache reuse.
#[tracing::instrument(skip(paths, cache_dir), fields(count = paths.len()))]
pub fn process_pdfs_summary(paths: &[&Path], cache_dir: &Path) -> ProcessSummary {
    let host = shared_host();
    let cache_dir_owned = cache_dir.to_path_buf();

    let results: Vec<ProcessResult> = paths
        .par_iter()
        .map(|path| {
            let path_buf = path.to_path_buf();

            let spans = match optimus_core::extract_spans(path) {
                Ok(s) => s,
                Err(e) => {
                    return (
                        path_buf,
                        Err((FailureStage::Ingestion, format!("extract_spans: {}", e))),
                    )
                }
            };

            match extract_from_spans(host, &spans, &cache_dir_owned) {
                Ok((record, _, _, _)) => (path_buf, Ok(record)),
                Err(e) => (path_buf, Err((FailureStage::Extraction, format!("{}", e)))),
            }
        })
        .collect();

    let mut success = 0usize;
    let mut failed = Vec::new();
    let mut records = Vec::new();

    for (path, result) in results {
        match result {
            Ok(record) => {
                success += 1;
                records.push(record);
            }
            Err((stage, error)) => {
                failed.push(ProcessFailure { path, stage, error });
            }
        }
    }

    ProcessSummary {
        success,
        failed,
        records,
    }
}

/// Serializes aggregated extraction records into analytics-ready Apache Arrow record batches.
#[tracing::instrument(skip(records))]
pub fn build_arrow_record_batch(records: &[ExtractedRecord]) -> Result<RecordBatch> {
    if records.is_empty() {
        return build_dynamic_arrow_batch(&[], &[]);
    }
    // Union every field across all records (sorted for deterministic output).
    // Deriving columns from `records[0]` alone silently dropped fields that
    // appear only in later, differently-shaped documents (mixed-layout batches).
    let mut field_set: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for r in records {
        for k in r.fields.keys() {
            field_set.insert(k.as_str());
        }
    }
    let field_names: Vec<&str> = field_set.into_iter().collect();
    build_arrow_batch_from_records(records, &field_names)
}

/// Builds an Arrow RecordBatch directly from `ExtractedRecord`s, avoiding the
/// intermediate `serde_json::Value` tree (which cloned every key and value).
fn build_arrow_batch_from_records(
    records: &[ExtractedRecord],
    field_names: &[&str],
) -> Result<RecordBatch> {
    let fields: Vec<Field> = field_names
        .iter()
        .map(|name| Field::new(*name, DataType::Utf8, true))
        .collect();
    let schema = Arc::new(Schema::new(fields));
    if records.is_empty() {
        return Ok(RecordBatch::new_empty(schema));
    }

    let mut builders: Vec<StringBuilder> = (0..field_names.len())
        .map(|_| StringBuilder::with_capacity(records.len(), records.len() * 24))
        .collect();

    for record in records {
        for (i, name) in field_names.iter().enumerate() {
            match record.fields.get(*name) {
                Some(serde_json::Value::Null) | None => builders[i].append_null(),
                Some(serde_json::Value::String(s)) => builders[i].append_value(s),
                Some(serde_json::Value::Number(n)) => builders[i].append_value(n.to_string()),
                Some(serde_json::Value::Bool(b)) => builders[i].append_value(b.to_string()),
                Some(other) => builders[i].append_value(other.to_string()),
            }
        }
    }

    let arrays: Vec<ArrayRef> = builders
        .into_iter()
        .map(|mut b| Arc::new(b.finish()) as ArrayRef)
        .collect();

    RecordBatch::try_new(schema, arrays).map_err(|e| anyhow!("Arrow batch build: {}", e))
}

/// Builds an Arrow RecordBatch from a flexible schema and dynamic JSON values.
/// Each field in `field_names` becomes a Utf8 column.
#[tracing::instrument(level = "debug", skip_all)]
pub fn build_dynamic_arrow_batch(
    records: &[serde_json::Value],
    field_names: &[&str],
) -> Result<RecordBatch> {
    if records.is_empty() {
        let fields: Vec<Field> = field_names
            .iter()
            .map(|name| Field::new(*name, DataType::Utf8, true))
            .collect();
        let schema = Arc::new(Schema::new(fields));
        return Ok(RecordBatch::new_empty(schema));
    }

    let mut builders: Vec<StringBuilder> = (0..field_names.len())
        .map(|_| StringBuilder::with_capacity(records.len(), records.len() * 24))
        .collect();

    for record in records {
        for (i, name) in field_names.iter().enumerate() {
            match record.get(*name) {
                Some(serde_json::Value::Null) | None => {
                    builders[i].append_null();
                }
                Some(serde_json::Value::String(s)) => builders[i].append_value(s),
                Some(serde_json::Value::Number(n)) => builders[i].append_value(n.to_string()),
                Some(serde_json::Value::Bool(b)) => builders[i].append_value(b.to_string()),
                Some(other) => builders[i].append_value(other.to_string()),
            }
        }
    }

    let arrays: Vec<ArrayRef> = builders
        .into_iter()
        .map(|mut b| Arc::new(b.finish()) as ArrayRef)
        .collect();

    let fields: Vec<Field> = field_names
        .iter()
        .map(|name| Field::new(*name, DataType::Utf8, true))
        .collect();

    let schema = Arc::new(Schema::new(fields));
    RecordBatch::try_new(schema, arrays).map_err(|e| anyhow!("Arrow batch build: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use optimus_core::TextSpan;

    #[test]
    fn test_end_to_end_runtime_jit() {
        let temp_dir = std::env::temp_dir();
        let cache_dir = temp_dir.join("optimus_test_cache");
        let _ = std::fs::remove_dir_all(&cache_dir);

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
            TextSpan {
                text: "INV-2026-001".to_string(),
                x0: 180.0,
                y0: 700.0,
                x1: 280.0,
                y1: 715.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Date:".to_string(),
                x0: 50.0,
                y0: 680.0,
                x1: 100.0,
                y1: 695.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "2026-05-23".to_string(),
                x0: 180.0,
                y0: 680.0,
                x1: 270.0,
                y1: 695.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Total:".to_string(),
                x0: 400.0,
                y0: 400.0,
                x1: 450.0,
                y1: 415.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "$500.50".to_string(),
                x0: 500.0,
                y0: 400.0,
                x1: 555.0,
                y1: 415.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
        ];

        let graph = optimus_core::build_spatial_graph(spans);
        let flat_graph = optimus_agent::serialize_flat_graph(&graph);
        let layout_id = optimus_router::calculate_layout_id(
            &graph
                .nodes
                .iter()
                .map(|n| n.span.clone())
                .collect::<Vec<_>>(),
        );

        let wasm_bytes =
            optimus_agent::compile_extraction_logic(&layout_id, &graph, "{}", &cache_dir).unwrap();

        let host = WasmHost::new();
        let extracted_json = host
            .execute_extraction(&layout_id, &wasm_bytes, &flat_graph)
            .unwrap();

        let record: ExtractedRecord = serde_json::from_str(&extracted_json).unwrap();
        assert_eq!(
            record.fields.get("invoice_number").and_then(|v| v.as_str()),
            Some("INV-2026-001")
        );
        assert_eq!(
            record.fields.get("date").and_then(|v| v.as_str()),
            Some("2026-05-23")
        );
        assert_eq!(
            record.fields.get("total").and_then(|v| v.as_str()),
            Some("$500.50")
        );

        // Verify module cache hit: second extraction should use cached module
        let extracted_json2 = host
            .execute_extraction(&layout_id, &wasm_bytes, &flat_graph)
            .unwrap();
        assert_eq!(extracted_json, extracted_json2);
        assert!(host.is_cached(&layout_id));

        // Pre-compile test
        let host2 = WasmHost::new();
        host2.precompile(&layout_id, &wasm_bytes).unwrap();
        assert!(host2.is_cached(&layout_id));

        let batch = build_arrow_record_batch(&[record]).unwrap();
        assert_eq!(batch.num_rows(), 1);
        assert_eq!(batch.num_columns(), 3);

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn test_dynamic_arrow_batch() {
        let records = vec![
            serde_json::json!({"field_a": "hello", "field_b": "42"}),
            serde_json::json!({"field_a": "world", "field_b": "99"}),
        ];
        let batch = build_dynamic_arrow_batch(&records, &["field_a", "field_b"]).unwrap();
        assert_eq!(batch.num_rows(), 2);
        assert_eq!(batch.num_columns(), 2);
    }

    #[test]
    fn test_dynamic_arrow_empty() {
        let batch = build_dynamic_arrow_batch(&[], &["col1", "col2"]).unwrap();
        assert_eq!(batch.num_rows(), 0);
        assert_eq!(batch.num_columns(), 2);
    }

    #[test]
    fn load_cached_wasm_repairs_missing_file_from_sled() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "d".repeat(64);
        let wasm = b"\0asm\x01\0\0\0".to_vec();
        let db = optimus_router::LayoutDb::open(dir.path()).unwrap();
        db.store(&layout_id, &wasm).unwrap();
        // sled holds an exclusive lock per path; release it before reopening.
        drop(db);

        let restored = load_cached_wasm(dir.path(), &layout_id).expect("sled fallback");
        assert_eq!(restored, wasm);
        assert_eq!(
            std::fs::read(dir.path().join(format!("{}.wasm", layout_id))).unwrap(),
            wasm,
            "repaired module should be written back to disk"
        );
    }

    #[test]
    fn load_cached_wasm_ignores_legacy_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "e".repeat(64);
        let db = optimus_router::LayoutDb::open(dir.path()).unwrap();
        db.store(&layout_id, b"cached").unwrap();
        drop(db);

        assert!(load_cached_wasm(dir.path(), &layout_id).is_none());
        assert!(!dir.path().join(format!("{}.wasm", layout_id)).exists());
    }

    #[test]
    fn arrow_batch_unions_fields_across_records() {
        // Two differently-shaped records (as in a mixed-layout batch): the union
        // of their fields must survive — previously only records[0]'s fields
        // were kept, silently dropping "y".
        let mut a = HashMap::new();
        a.insert("x".to_string(), serde_json::json!("1"));
        let mut b = HashMap::new();
        b.insert("y".to_string(), serde_json::json!("2"));
        let records = vec![ExtractedRecord { fields: a }, ExtractedRecord { fields: b }];

        let batch = build_arrow_record_batch(&records).unwrap();
        assert_eq!(batch.num_rows(), 2);
        let names: Vec<String> = batch
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        assert!(names.iter().any(|n| n == "x"), "missing x in {names:?}");
        assert!(names.iter().any(|n| n == "y"), "missing y in {names:?}");
    }
}
