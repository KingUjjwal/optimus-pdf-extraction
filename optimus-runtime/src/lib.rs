use anyhow::{anyhow, Result};
#[cfg(feature = "arrow")]
use arrow_array::builder::StringBuilder;
#[cfg(feature = "arrow")]
use arrow_array::{ArrayRef, RecordBatch};
#[cfg(feature = "arrow")]
use arrow_schema::{DataType, Field, Schema};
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
    module_cache: Arc<std::sync::RwLock<HashMap<String, CachedModule>>>,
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
            module_cache: Arc::new(std::sync::RwLock::new(HashMap::new())),
        }
    }

    /// Acquire a read guard on the module cache, recovering from a poisoned lock.
    fn cache_read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<String, CachedModule>> {
        self.module_cache.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Acquire a write guard on the module cache, recovering from a poisoned lock.
    fn cache_write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<String, CachedModule>> {
        self.module_cache.write().unwrap_or_else(|e| e.into_inner())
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
            let cache = self.cache_read();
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
        self.cache_write()
            .insert(layout_id.to_string(), CachedModule { hash, module });
        Ok(result)
    }

    /// Pre-compile a WASM module and store it in the cache without executing.
    /// Compiles `wasm_bytes` and validates that the module exposes the host ABI.
    ///
    /// The blake3 fast path is essential: `shared_host` is process-wide, so a
    /// batch of N documents sharing one layout must JIT once, not N times.
    #[tracing::instrument(skip(self, wasm_bytes), fields(layout_id = %layout_id))]
    pub fn precompile(&self, layout_id: &str, wasm_bytes: &[u8]) -> Result<()> {
        let hash = blake3::hash(wasm_bytes);
        if self
            .cache_read()
            .get(layout_id)
            .is_some_and(|cached| cached.hash == hash)
        {
            return Ok(());
        }
        let module = Module::new(&self.engine, wasm_bytes)?;
        // A header-only or truncated-but-valid module compiles fine yet cannot be
        // driven. Validating the ABI here lets callers treat such a cache entry as
        // a miss instead of failing at extraction time.
        for export in ["memory", "alloc", "extract", "free_buf"] {
            let ok = match module.get_export(export) {
                Some(ExternType::Memory(_)) => export == "memory",
                Some(ExternType::Func(_)) => export != "memory",
                _ => false,
            };
            if !ok {
                return Err(anyhow!(
                    "module export `{export}` is missing or the wrong kind"
                ));
            }
        }
        self.cache_write()
            .insert(layout_id.to_string(), CachedModule { hash, module });
        Ok(())
    }

    /// Drop a compiled module from the cache (e.g. after clearing a layout).
    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn invalidate(&self, layout_id: &str) {
        self.cache_write().remove(layout_id);
    }

    /// Check if a layout is already cached.
    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn is_cached(&self, layout_id: &str) -> bool {
        self.cache_read().contains_key(layout_id)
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

/// Loads a cached WASM module from `{cache_dir}/{layout_id}.wasm`.
///
/// `optimus_agent::compile_extraction_logic` writes the module atomically, so
/// the file is the single source of truth: a missing file is a plain cache miss
/// and non-WASM content (no `\\0asm` magic, e.g. an older `"cached"` placeholder)
/// is ignored rather than executed.
fn load_cached_wasm(cache_dir: &Path, layout_id: &str) -> Option<Vec<u8>> {
    let wasm_path = cache_dir.join(format!("{}.wasm", layout_id));
    if let Ok(bytes) = std::fs::read(&wasm_path) {
        // Magic + version 1. A 4-byte/truncated header is a miss, so the caller
        // recompiles instead of handing a doomed module to Cranelift.
        if bytes.len() >= 8 && bytes.starts_with(b"\0asm\x01\0\0\0") {
            return Some(bytes);
        }
        tracing::warn!("ignoring corrupt cached module {:?}", wasm_path);
    }
    None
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
    let mut cached_bytes = if cache_ready {
        load_cached_wasm(cache_dir, &layout_id)
    } else {
        None
    };
    // A `.wasm` with a valid header can still be truncated or corrupted; JIT-ing it
    // is the only real validation. On failure, discard the in-memory module and fall
    // through to a fresh compile instead of failing this layout forever (there is no
    // sled fallback to restore from any more).
    //
    // Do not delete the on-disk pair here: we hold no cross-process lock, and a
    // concurrent CLI/desktop compile of this layout could be publishing it right
    // now. The fallback compile's `clear_stale_artifacts` prunes both files under
    // the per-layout lock.
    if let Some(bytes) = cached_bytes.as_deref() {
        // The manifest records the BLAKE3 of the `.wasm` it describes. A mismatch
        // means the cached pair was published torn (e.g. another process was
        // compiling this layout while we read it), so neither file is trustworthy.
        let manifest_ok = optimus_agent::manifest_wasm_matches(&layout_id, cache_dir, bytes);
        if !manifest_ok {
            tracing::warn!(
                "cached module for {} does not match its manifest; recompiling",
                layout_id
            );
            host.invalidate(&layout_id);
            cached_bytes = None;
        } else if let Err(error) = host.precompile(&layout_id, bytes) {
            tracing::warn!(
                "discarding unusable cached module for {}: {}",
                layout_id,
                error
            );
            host.invalidate(&layout_id);
            cached_bytes = None;
        }
    }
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
                    let inferred = optimus_agent::discover_schema_from_spans_with_features(
                        &core_spans,
                        &features,
                    );
                    // A label-less document (prose, tables without detected
                    // columns) yields an empty schema. Fail fast with an
                    // actionable message instead of compiling a phantom
                    // schema and dying in extraction validation.
                    let empty = serde_json::from_str::<serde_json::Value>(&inferred)
                        .ok()
                        .and_then(|v| v.as_object().map(|o| o.is_empty()))
                        .unwrap_or(false);
                    if empty {
                        anyhow::bail!(
                            "no extractable fields found in document: no field labels detected"
                        );
                    }
                    inferred
                }
            };
            let bytes = optimus_agent::compile_extraction_logic(
                &layout_id,
                &graph,
                &effective_schema,
                cache_dir,
            )
            .map_err(|e| anyhow!("compile {}: {}", layout_id, e))?;
            bytes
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
#[cfg(feature = "arrow")]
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
#[cfg(feature = "arrow")]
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
#[cfg(feature = "arrow")]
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
#[cfg(feature = "arrow")]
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

        #[cfg(feature = "arrow")]
        {
            let batch = build_arrow_record_batch(&[record]).unwrap();
            assert_eq!(batch.num_rows(), 1);
            assert_eq!(batch.num_columns(), 3);
        }

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[cfg(feature = "arrow")]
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

    #[cfg(feature = "arrow")]
    #[test]
    fn test_dynamic_arrow_empty() {
        let batch = build_dynamic_arrow_batch(&[], &["col1", "col2"]).unwrap();
        assert_eq!(batch.num_rows(), 0);
        assert_eq!(batch.num_columns(), 2);
    }

    #[test]
    fn load_cached_wasm_reads_disk_module() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "d".repeat(64);
        let wasm = b"\0asm\x01\0\0\0".to_vec();
        std::fs::write(dir.path().join(format!("{}.wasm", layout_id)), &wasm).unwrap();

        let loaded = load_cached_wasm(dir.path(), &layout_id).expect("on-disk module");
        assert_eq!(loaded, wasm);
    }

    #[test]
    fn load_cached_wasm_rejects_non_wasm_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "e".repeat(64);
        std::fs::write(dir.path().join(format!("{}.wasm", layout_id)), b"cached").unwrap();

        assert!(load_cached_wasm(dir.path(), &layout_id).is_none());
    }

    #[cfg(feature = "arrow")]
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

    #[test]
    fn extract_from_spans_writes_wasm_to_disk() {
        let dir = tempfile::tempdir().unwrap();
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
                text: "INV-2026-099".to_string(),
                x0: 180.0,
                y0: 700.0,
                x1: 280.0,
                y1: 715.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
        ];

        let host = WasmHost::new();
        let (record, _conf, layout_id, was_cached) =
            extract_from_spans_with_schema(&host, &spans, dir.path(), None).unwrap();
        assert!(!was_cached);
        assert_eq!(
            record.fields.get("invoice_number").and_then(|v| v.as_str()),
            Some("INV-2026-099")
        );

        // `compile_extraction_logic` must leave the module on disk for the next run.
        let wasm_path = dir.path().join(format!("{}.wasm", layout_id));
        let stored = std::fs::read(&wasm_path).expect("compiled module on disk");
        assert!(stored.starts_with(b"\0asm"));

        // Second run must hit the on-disk cache instead of recompiling.
        let (_record, _conf, cached_layout_id, was_cached) =
            extract_from_spans_with_schema(&host, &spans, dir.path(), None).unwrap();
        assert_eq!(cached_layout_id, layout_id);
        assert!(
            was_cached,
            "second extraction should reuse the cached module"
        );
    }

    #[test]
    fn corrupt_cached_module_is_invalidated_and_recompiled() {
        let dir = tempfile::tempdir().unwrap();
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
                text: "INV-2026-099".to_string(),
                x0: 180.0,
                y0: 700.0,
                x1: 280.0,
                y1: 715.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
        ];

        let host = WasmHost::new();
        let (_, _, layout_id, was_cached) =
            extract_from_spans_with_schema(&host, &spans, dir.path(), None).unwrap();
        assert!(!was_cached);

        // A valid 8-byte header passes `is_layout_cached`, the manifest gate and
        // `load_cached_wasm`, but Cranelift cannot decode it. The runtime must
        // prune and recompile instead of failing on this layout forever.
        let wasm_path = dir.path().join(format!("{}.wasm", layout_id));
        std::fs::write(&wasm_path, b"\0asm\x01\0\0\0").unwrap();

        let (_, _, recompiled_layout_id, was_cached) =
            extract_from_spans_with_schema(&host, &spans, dir.path(), None).unwrap();
        assert_eq!(recompiled_layout_id, layout_id);
        assert!(
            !was_cached,
            "a poisoned cache entry must not be reported as a hit"
        );
        assert!(
            std::fs::metadata(&wasm_path).unwrap().len() > 8,
            "a fresh module should have been published over the truncated one"
        );
    }

    #[test]
    fn mismatched_manifest_and_wasm_are_recompiled() {
        let dir = tempfile::tempdir().unwrap();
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
                text: "INV-2026-099".to_string(),
                x0: 180.0,
                y0: 700.0,
                x1: 280.0,
                y1: 715.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
        ];

        let host = WasmHost::new();
        let (_, _, layout_id, was_cached) =
            extract_from_spans_with_schema(&host, &spans, dir.path(), None).unwrap();
        assert!(!was_cached, "the first run must compile");

        // Simulate a torn publish: the manifest still parses and is cache-current,
        // but its hash no longer describes the module on disk.
        let manifest_path = dir.path().join(&layout_id).join("manifest.json");
        let mut manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let created_at_before = manifest["created_at"]
            .as_str()
            .expect("first manifest carries created_at")
            .to_string();
        manifest["wasm_blake3"] = serde_json::json!("0".repeat(64));
        std::fs::write(
            &manifest_path,
            serde_json::to_string(&manifest).unwrap().as_bytes(),
        )
        .unwrap();

        let (_, _, recompiled_layout_id, was_cached) =
            extract_from_spans_with_schema(&host, &spans, dir.path(), None).unwrap();
        assert_eq!(recompiled_layout_id, layout_id);
        assert!(
            !was_cached,
            "a manifest/byte mismatch must not be reported as a cache hit"
        );

        let wasm_path = dir.path().join(format!("{}.wasm", layout_id));
        let wasm = std::fs::read(&wasm_path).expect("recompiled module on disk");
        assert!(
            wasm.len() > 8 && wasm.starts_with(b"\0asm"),
            "a fresh, valid module should have been published over the mismatched one"
        );

        // The republished manifest must describe the module it sits next to.
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let expected = blake3::hash(&wasm).to_hex().to_string();
        assert_eq!(manifest["wasm_blake3"].as_str(), Some(expected.as_str()));
        // A new `created_at` proves the manifest was rewritten by a real compile,
        // independent of whether the precompile/ABI path also rejected the module.
        assert_ne!(
            manifest["created_at"].as_str(),
            Some(created_at_before.as_str()),
            "a fresh compile must republish the manifest"
        );
    }

    #[test]
    fn extract_from_spans_without_labels_fails_fast_with_clear_error() {
        // Prose-only spans: no labels, no detected table. Extraction must fail
        // immediately with an actionable message instead of compiling the
        // phantom fallback invoice schema and failing validation.
        fn span(text: &str, y: f32) -> TextSpan {
            TextSpan {
                text: text.into(),
                x0: 50.0,
                y0: y,
                x1: 400.0,
                y1: y + 12.0,
                page: Some(1),
                font_size: 12.0,
                is_bold: false,
                is_italic: false,
            }
        }
        let spans = vec![
            span("This is just a paragraph of ordinary prose text.", 700.0),
            span("It has no labels and no key value pairs at all.", 680.0),
        ];
        let dir = tempfile::tempdir().unwrap();
        let host = WasmHost::new();
        let err = extract_from_spans(&host, &spans, dir.path())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no extractable fields"),
            "unexpected error: {err}"
        );
    }
}
