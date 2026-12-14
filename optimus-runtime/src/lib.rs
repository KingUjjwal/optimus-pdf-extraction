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
#[tracing::instrument(level = "trace", skip_all)]
pub fn parse_extracted_with_confidence(
    output_json: &str,
) -> Result<(ExtractedRecord, HashMap<String, String>)> {
    let mut fields: HashMap<String, serde_json::Value> = serde_json::from_str(output_json)?;
    let confidence = match fields.remove("_confidence") {
        Some(serde_json::Value::Object(conf)) => conf
            .into_iter()
            .filter_map(|(key, value)| match value {
                serde_json::Value::String(value) => Some((key, value)),
                _ => None,
            })
            .collect(),
        _ => HashMap::new(),
    };
    Ok((ExtractedRecord { fields }, confidence))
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

#[derive(Clone, PartialEq, Eq)]
struct DiskSig {
    wasm_len: u64,
    wasm_modified: Option<std::time::SystemTime>,
    manifest_len: u64,
    manifest_modified: Option<std::time::SystemTime>,
    plan_meta: Option<(u64, Option<std::time::SystemTime>)>,
    schema: String,
    cache_version: u32,
}

/// A compiled module plus a hash of the bytes it was built from, so a recompile
/// (e.g. after a schema edit) invalidates the cached module automatically.
/// An optional Tier-1 declarative plan is stored only after it has been bound
/// to these exact bytes and verified for sample + counterfactual parity.
struct CachedModule {
    hash: blake3::Hash,
    instance: InstancePre<StoreLimits>,
    disk_sig: Option<DiskSig>,
    plan: Option<optimus_agent::ExtractionPlan>,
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
    /// Initializes and configures the embedded Wasmtime engine with pooling
    /// instance allocation (falling back to on-demand allocation if unsupported).
    #[tracing::instrument]
    pub fn new() -> Self {
        let mut pool = wasmtime::PoolingAllocationConfig::default();
        pool.total_core_instances(32)
            .total_memories(32)
            .total_tables(32)
            .max_memories_per_module(1)
            .max_tables_per_module(1)
            .max_memory_size(32 * 1024 * 1024);

        let mut pooled_cfg = Config::new();
        pooled_cfg.cranelift_opt_level(OptLevel::Speed);
        pooled_cfg.consume_fuel(true);
        pooled_cfg.allocation_strategy(wasmtime::InstanceAllocationStrategy::Pooling(pool));

        let engine = match Engine::new(&pooled_cfg) {
            Ok(e) => e,
            Err(err) => {
                tracing::debug!(
                    "Pooling Wasmtime engine unavailable ({err}); using on-demand allocator"
                );
                let mut config = Config::new();
                config.cranelift_opt_level(OptLevel::Speed);
                config.memory_reservation(100 * 1024 * 1024);
                config.consume_fuel(true);
                Engine::new(&config).expect("failed to build fallback wasmtime engine")
            }
        };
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

    /// Execute the cached module against the current document's graph.
    #[tracing::instrument(skip(self, wasm_bytes, flat_graph), fields(layout_id = %layout_id))]
    pub fn execute_extraction(
        &self,
        layout_id: &str,
        wasm_bytes: &[u8],
        flat_graph: &str,
    ) -> Result<String> {
        self.execute_extraction_bytes(layout_id, wasm_bytes, flat_graph.as_bytes())
    }

    /// Execute the cached module against a raw (OPTG binary or text) graph payload.
    #[tracing::instrument(skip(self, wasm_bytes, graph_bytes), fields(layout_id = %layout_id))]
    pub fn execute_extraction_bytes(
        &self,
        layout_id: &str,
        wasm_bytes: &[u8],
        graph_bytes: &[u8],
    ) -> Result<String> {
        let instance = self.prepare_module(layout_id, wasm_bytes)?;
        self.run_module(&instance, graph_bytes)
    }

    /// Precompile a WASM module and validate that it exposes the host ABI.
    #[tracing::instrument(skip(self, wasm_bytes), fields(layout_id = %layout_id))]
    pub fn precompile(&self, layout_id: &str, wasm_bytes: &[u8]) -> Result<()> {
        self.prepare_module(layout_id, wasm_bytes).map(|_| ())
    }

    /// Precompile all valid `{layout_id}.wasm` modules in `cache_dir` in parallel.
    #[tracing::instrument(skip_all)]
    pub fn precompile_cache_dir(&self, cache_dir: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(cache_dir) else {
            return 0;
        };
        let ids: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) != Some("wasm") {
                    return None;
                }
                let stem = p.file_stem()?.to_str()?;
                optimus_router::is_valid_layout_id(stem).then(|| stem.to_string())
            })
            .collect();
        ids.par_iter()
            .filter(|id| {
                if let Some(bytes) = load_cached_wasm(cache_dir, id) {
                    if let Ok(manifest) = optimus_agent::read_bound_manifest(id, cache_dir, &bytes)
                    {
                        let sig = disk_sig_for_primary(cache_dir, id, &manifest);
                        let plan = optimus_agent::load_verified_plan(
                            id,
                            cache_dir,
                            &manifest.schema,
                            &bytes,
                        );
                        return self
                            .prepare_module_with_artifacts(id, &bytes, sig, plan)
                            .is_ok();
                    }
                }
                false
            })
            .count()
    }

    /// Execute an already-cached WASM module without reading or hashing `wasm_bytes` again.
    #[tracing::instrument(skip(self, flat_graph), fields(layout_id = %layout_id))]
    pub fn execute_cached(&self, layout_id: &str, flat_graph: &str) -> Result<String> {
        self.execute_cached_bytes(layout_id, flat_graph.as_bytes())
    }

    /// Execute an already-cached WASM module with a raw OPTG binary or text payload.
    #[tracing::instrument(skip(self, graph_bytes), fields(layout_id = %layout_id))]
    pub fn execute_cached_bytes(&self, layout_id: &str, graph_bytes: &[u8]) -> Result<String> {
        let instance = self
            .cache_read()
            .get(layout_id)
            .map(|cached| cached.instance.clone())
            .ok_or_else(|| anyhow!("layout `{layout_id}` is not precompiled in WasmHost"))?;
        self.run_module(&instance, graph_bytes)
    }

    fn prepare_module(
        &self,
        layout_id: &str,
        wasm_bytes: &[u8],
    ) -> Result<InstancePre<StoreLimits>> {
        self.prepare_module_with_sig(layout_id, wasm_bytes, None)
    }

    fn prepare_module_with_sig(
        &self,
        cache_key: &str,
        wasm_bytes: &[u8],
        disk_sig: Option<DiskSig>,
    ) -> Result<InstancePre<StoreLimits>> {
        self.prepare_module_with_artifacts(cache_key, wasm_bytes, disk_sig, None)
    }

    fn prepare_module_with_artifacts(
        &self,
        cache_key: &str,
        wasm_bytes: &[u8],
        disk_sig: Option<DiskSig>,
        plan: Option<optimus_agent::ExtractionPlan>,
    ) -> Result<InstancePre<StoreLimits>> {
        let hash = blake3::hash(wasm_bytes);
        let fast_hit = {
            let guard = self.cache_read();
            guard
                .get(cache_key)
                .filter(|cached| cached.hash == hash)
                .map(|cached| (cached.instance.clone(), cached.disk_sig != disk_sig))
        };
        if let Some((instance, sig_changed)) = fast_hit {
            if disk_sig.is_some() && sig_changed {
                if let Some(slot) = self.cache_write().get_mut(cache_key) {
                    slot.disk_sig = disk_sig;
                    slot.plan = plan;
                }
            }
            return Ok(instance);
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
        let instance = Linker::new(&self.engine).instantiate_pre(&module)?;
        self.cache_write().insert(
            cache_key.to_string(),
            CachedModule {
                hash,
                instance: instance.clone(),
                disk_sig,
                plan,
            },
        );
        Ok(instance)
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
    fn run_module(
        &self,
        compiled: &InstancePre<StoreLimits>,
        graph_bytes: &[u8],
    ) -> Result<String> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(100 * 1024 * 1024)
            .build();
        let mut store = Store::new(&self.engine, limits);
        store.limiter(|limits| limits);
        // Fuel cap: 1e9 instructions is generous headroom for large documents
        // while still bounding runaway guest code.
        store.set_fuel(1_000_000_000u64)?;
        let instance = compiled.instantiate(&mut store)?;

        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| anyhow!("Failed to export memory from WASM guest"))?;

        let alloc_fn = instance.get_typed_func::<u32, u32>(&mut store, "alloc")?;
        let extract_fn = instance.get_typed_func::<(u32, u32), u32>(&mut store, "extract")?;
        let free_buf_fn = instance.get_typed_func::<(u32, u32), ()>(&mut store, "free_buf")?;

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
#[tracing::instrument(skip_all, fields(span_count = spans.len()))]
pub fn extract_from_spans(
    host: &WasmHost,
    spans: &[optimus_core::TextSpan],
    cache_dir: &Path,
) -> Result<(ExtractedRecord, HashMap<String, String>, String, bool)> {
    extract_from_spans_with_schema(host, spans, cache_dir, None)
}

fn file_stat(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

fn disk_sig_for_primary(
    cache_dir: &Path,
    layout_id: &str,
    manifest: &optimus_agent::LayoutManifest,
) -> Option<DiskSig> {
    let (wasm_len, wasm_modified) = file_stat(&cache_dir.join(format!("{layout_id}.wasm")))?;
    let (manifest_len, manifest_modified) =
        file_stat(&cache_dir.join(layout_id).join("manifest.json"))?;
    let plan_meta = file_stat(&cache_dir.join(layout_id).join("plan.json"));
    Some(DiskSig {
        wasm_len,
        wasm_modified,
        manifest_len,
        manifest_modified,
        plan_meta,
        schema: manifest.schema.clone(),
        cache_version: manifest.cache_version,
    })
}

/// Like `extract_from_spans`, with an optional explicit schema. A cached
/// extractor must implement that schema before it can be reused.
#[tracing::instrument(skip(host, spans, cache_dir, schema), fields(span_count = spans.len()))]
pub fn extract_from_spans_with_schema(
    host: &WasmHost,
    spans: &[optimus_core::TextSpan],
    cache_dir: &Path,
    schema: Option<&str>,
) -> Result<(ExtractedRecord, HashMap<String, String>, String, bool)> {
    let graph = optimus_core::build_spatial_graph(spans);
    let layout_id = optimus_router::calculate_layout_id(spans);

    let schema = schema
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "{}");

    type CachedExtraction = (
        InstancePre<StoreLimits>,
        u32,
        Option<optimus_agent::ExtractionPlan>,
    );

    // Fast path: stat primary .wasm + manifest.json + plan.json and reuse the
    // in-memory InstancePre/plan without reading or hashing disk bytes when unchanged.
    let mem_hit = (|| -> Option<CachedExtraction> {
        let (wasm_len, wasm_modified) = file_stat(&cache_dir.join(format!("{layout_id}.wasm")))?;
        let (manifest_len, manifest_modified) =
            file_stat(&cache_dir.join(&layout_id).join("manifest.json"))?;
        let plan_meta = file_stat(&cache_dir.join(&layout_id).join("plan.json"));
        let guard = host.cache_read();
        let cached = guard.get(&layout_id)?;
        let sig = cached.disk_sig.as_ref()?;
        if sig.wasm_len == wasm_len
            && sig.wasm_modified == wasm_modified
            && sig.manifest_len == manifest_len
            && sig.manifest_modified == manifest_modified
            && sig.plan_meta == plan_meta
            && sig.cache_version == optimus_agent::CACHE_VERSION
            && schema.is_none_or(|req| optimus_agent::schemas_match(req, &sig.schema))
        {
            Some((
                cached.instance.clone(),
                sig.cache_version,
                cached.plan.clone(),
            ))
        } else {
            None
        }
    })();

    let cached_instance = if let Some(hit) = mem_hit {
        Some(hit)
    } else {
        load_cached_wasm(cache_dir, &layout_id)
            .and_then(|bytes| {
                optimus_agent::read_bound_manifest(&layout_id, cache_dir, &bytes)
                    .ok()
                    .filter(|manifest| {
                        schema.is_none_or(|requested| {
                            optimus_agent::schemas_match(requested, &manifest.schema)
                        })
                    })
                    .and_then(|manifest| {
                        let sig = disk_sig_for_primary(cache_dir, &layout_id, &manifest);
                        let ver = manifest.cache_version;
                        let plan = optimus_agent::load_verified_plan(
                            &layout_id,
                            cache_dir,
                            &manifest.schema,
                            &bytes,
                        );
                        match host.prepare_module_with_artifacts(
                            &layout_id,
                            &bytes,
                            sig,
                            plan.clone(),
                        ) {
                            Ok(instance) => Some((instance, ver, plan)),
                            Err(error) => {
                                tracing::warn!(
                                    "discarding unusable cached module for {layout_id}: {error}"
                                );
                                None
                            }
                        }
                    })
            })
            .or_else(|| {
                let requested = schema?;
                let (bytes, variant_key) =
                    optimus_agent::load_bound_variant(&layout_id, cache_dir, requested)?;
                let plan = optimus_agent::load_verified_variant_plan(
                    &layout_id, cache_dir, requested, &bytes,
                );
                host.prepare_module_with_artifacts(&variant_key, &bytes, None, plan.clone())
                    .ok()
                    .map(|inst| (inst, optimus_agent::CACHE_VERSION, plan))
            })
    };
    let was_cached = cached_instance.is_some();

    let (instance, cache_version, plan) = match cached_instance {
        Some(hit) => hit,
        None => {
            // An explicit, non-empty schema wins; otherwise infer deterministically,
            // computing the document features once and reusing them.
            let effective_schema = match schema {
                Some(s) => s.to_string(),
                _ => {
                    let features = optimus_agent::DocumentFeatures::compute(spans);
                    let inferred =
                        optimus_agent::discover_schema_from_spans_with_features(spans, &features);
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
            let flat_graph = optimus_agent::serialize_flat_graph(&graph);
            let bytes = optimus_agent::compile_extraction_logic_sync_if_missing_with_flat_graph(
                &layout_id,
                &graph,
                Some(&flat_graph),
                &effective_schema,
                cache_dir,
            )
            .map_err(|e| anyhow!("compile {}: {}", layout_id, e))?;
            let manifest_opt =
                optimus_agent::read_bound_manifest(&layout_id, cache_dir, &bytes).ok();
            let sig = manifest_opt
                .as_ref()
                .and_then(|m| disk_sig_for_primary(cache_dir, &layout_id, m));
            let ver = manifest_opt
                .as_ref()
                .map(|m| m.cache_version)
                .unwrap_or(optimus_agent::CACHE_VERSION);
            let plan = manifest_opt.as_ref().and_then(|m| {
                optimus_agent::load_verified_plan(&layout_id, cache_dir, &m.schema, &bytes)
            });
            (
                host.prepare_module_with_artifacts(&layout_id, &bytes, sig, plan.clone())?,
                ver,
                plan,
            )
        }
    };

    // Tier-1 declarative fast path: only reached when the persisted plan is
    // versioned, schema-matched, bound to the exact verified WASM bytes, and
    // passed exact sample + counterfactual parity validation at compile time.
    if let Some(plan) = plan.as_ref() {
        let fields: HashMap<String, serde_json::Value> =
            plan.evaluate_spatial(&graph).into_iter().collect();
        return Ok((
            ExtractedRecord { fields },
            HashMap::new(),
            layout_id,
            was_cached,
        ));
    }

    let output_json = if cache_version >= 8 {
        let graph_bytes = optimus_agent::serialize_flat_graph_bytes(&graph);
        host.run_module(&instance, &graph_bytes)?
    } else {
        let flat_graph = optimus_agent::serialize_flat_graph(&graph);
        host.run_module(&instance, flat_graph.as_bytes())?
    };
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

#[cfg(feature = "arrow")]
fn append_json_cell_to_string(
    builder: &mut StringBuilder,
    val: Option<&serde_json::Value>,
    scratch: &mut String,
) {
    use std::fmt::Write as _;
    match val {
        Some(serde_json::Value::Null) | None => builder.append_null(),
        Some(serde_json::Value::String(s)) => builder.append_value(s),
        Some(serde_json::Value::Number(n)) => {
            scratch.clear();
            let _ = write!(scratch, "{n}");
            builder.append_value(&scratch);
        }
        Some(serde_json::Value::Bool(b)) => builder.append_value(if *b { "true" } else { "false" }),
        Some(other) => {
            scratch.clear();
            let _ = write!(scratch, "{other}");
            builder.append_value(&scratch);
        }
    }
}

/// Builds an Arrow RecordBatch directly from `ExtractedRecord`s, avoiding per-cell
/// `serde_json` tree cloning and intermediate string heap allocations.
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
    let mut scratch = String::with_capacity(64);

    for record in records {
        for (i, name) in field_names.iter().enumerate() {
            append_json_cell_to_string(&mut builders[i], record.fields.get(*name), &mut scratch);
        }
    }

    let arrays: Vec<ArrayRef> = builders
        .into_iter()
        .map(|mut b| Arc::new(b.finish()) as ArrayRef)
        .collect();

    RecordBatch::try_new(schema, arrays).map_err(|e| anyhow!("Arrow batch build: {}", e))
}

/// Builds a type-inferred Arrow RecordBatch from `ExtractedRecord`s: homogeneous
/// numeric columns use `DataType::Float64`, homogeneous boolean columns use
/// `DataType::Boolean`, and all other/composite columns use `DataType::Utf8`.
#[cfg(feature = "arrow")]
#[tracing::instrument(skip(records))]
pub fn build_typed_arrow_record_batch(records: &[ExtractedRecord]) -> Result<RecordBatch> {
    if records.is_empty() {
        return build_dynamic_arrow_batch(&[], &[]);
    }
    let mut field_set: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for r in records {
        for k in r.fields.keys() {
            field_set.insert(k.as_str());
        }
    }
    let field_names: Vec<&str> = field_set.into_iter().collect();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ColKind {
        Empty,
        Float64,
        Boolean,
        Utf8,
    }

    let mut kinds = vec![ColKind::Empty; field_names.len()];
    for r in records {
        for (i, name) in field_names.iter().enumerate() {
            let next = match r.fields.get(*name) {
                Some(serde_json::Value::Null) | None => ColKind::Empty,
                Some(serde_json::Value::Number(n)) if n.as_f64().is_some() => ColKind::Float64,
                Some(serde_json::Value::Bool(_)) => ColKind::Boolean,
                Some(_) => ColKind::Utf8,
            };
            kinds[i] = match (kinds[i], next) {
                (k, ColKind::Empty) | (ColKind::Empty, k) => k,
                (a, b) if a == b => a,
                _ => ColKind::Utf8,
            };
        }
    }

    let fields: Vec<Field> = field_names
        .iter()
        .zip(kinds.iter())
        .map(|(name, kind)| {
            let dt = match kind {
                ColKind::Float64 => DataType::Float64,
                ColKind::Boolean => DataType::Boolean,
                ColKind::Utf8 | ColKind::Empty => DataType::Utf8,
            };
            Field::new(*name, dt, true)
        })
        .collect();
    let schema = Arc::new(Schema::new(fields));

    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(field_names.len());
    let mut scratch = String::with_capacity(64);
    for (name, kind) in field_names.iter().zip(kinds.iter()) {
        match kind {
            ColKind::Float64 => {
                let mut b = arrow_array::builder::Float64Builder::with_capacity(records.len());
                for r in records {
                    match r.fields.get(*name).and_then(|v| v.as_f64()) {
                        Some(f) => b.append_value(f),
                        None => b.append_null(),
                    }
                }
                arrays.push(Arc::new(b.finish()));
            }
            ColKind::Boolean => {
                let mut b = arrow_array::builder::BooleanBuilder::with_capacity(records.len());
                for r in records {
                    match r.fields.get(*name).and_then(|v| v.as_bool()) {
                        Some(flag) => b.append_value(flag),
                        None => b.append_null(),
                    }
                }
                arrays.push(Arc::new(b.finish()));
            }
            ColKind::Utf8 | ColKind::Empty => {
                let mut b = StringBuilder::with_capacity(records.len(), records.len() * 24);
                for r in records {
                    append_json_cell_to_string(&mut b, r.fields.get(*name), &mut scratch);
                }
                arrays.push(Arc::new(b.finish()));
            }
        }
    }

    RecordBatch::try_new(schema, arrays).map_err(|e| anyhow!("Typed Arrow batch build: {}", e))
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
    let mut scratch = String::with_capacity(64);

    for record in records {
        for (i, name) in field_names.iter().enumerate() {
            append_json_cell_to_string(&mut builders[i], record.get(*name), &mut scratch);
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
        assert!(
            host2.execute_cached("missing-layout", &flat_graph).is_err(),
            "uncached execute_cached must return an error"
        );
        host2.precompile(&layout_id, &wasm_bytes).unwrap();
        assert!(host2.is_cached(&layout_id));
        let extracted_json3 = host2.execute_cached(&layout_id, &flat_graph).unwrap();
        assert_eq!(extracted_json, extracted_json3);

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

    #[cfg(feature = "arrow")]
    #[test]
    fn typed_arrow_record_batch_infers_float_and_bool() {
        let mut r1 = HashMap::new();
        r1.insert("amount".to_string(), serde_json::json!(42.5));
        r1.insert("paid".to_string(), serde_json::json!(true));
        r1.insert("label".to_string(), serde_json::json!("INV-1"));

        let mut r2 = HashMap::new();
        r2.insert("amount".to_string(), serde_json::json!(10));
        r2.insert("paid".to_string(), serde_json::json!(false));
        r2.insert("label".to_string(), serde_json::json!("INV-2"));

        let batch = build_typed_arrow_record_batch(&[
            ExtractedRecord { fields: r1 },
            ExtractedRecord { fields: r2 },
        ])
        .unwrap();
        assert_eq!(batch.num_rows(), 2);
        let schema = batch.schema();
        assert_eq!(
            schema.field_with_name("amount").unwrap().data_type(),
            &DataType::Float64
        );
        assert_eq!(
            schema.field_with_name("paid").unwrap().data_type(),
            &DataType::Boolean
        );
        assert_eq!(
            schema.field_with_name("label").unwrap().data_type(),
            &DataType::Utf8
        );
    }

    #[test]
    fn extract_from_spans_writes_wasm_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut spans = vec![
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

        // A different document with the same geometry must read its own value
        // even when a fresh host loads the extractor from disk.
        spans[2].text = "INV-2026-100".into();
        let host = WasmHost::new();
        let (record, _conf, cached_layout_id, was_cached) =
            extract_from_spans_with_schema(&host, &spans, dir.path(), None).unwrap();
        assert_eq!(cached_layout_id, layout_id);
        assert!(
            was_cached,
            "second extraction should reuse the cached module"
        );
        assert_eq!(record.fields["invoice_number"], "INV-2026-100");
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

    #[test]
    fn multiple_schemas_on_one_layout_both_hit_cache() {
        let dir = tempfile::tempdir().unwrap();
        let host = WasmHost::new();
        let span = |text: &str, x0: f32, y0: f32| optimus_core::TextSpan {
            text: text.into(),
            x0,
            y0,
            x1: x0 + 60.0,
            y1: y0 + 12.0,
            page: Some(1),
            font_size: 12.0,
            is_bold: false,
            is_italic: false,
        };
        let spans = vec![
            span("Invoice Number:", 50.0, 700.0),
            span("INV-100", 180.0, 700.0),
            span("Total:", 50.0, 680.0),
            span("$99.00", 180.0, 680.0),
        ];

        let schema_a = r#"{"invoice_number":"string"}"#;
        let schema_b = r#"{"invoice_number":"string","total":"string"}"#;

        let (rec_a1, _, _, hit_a1) =
            extract_from_spans_with_schema(&host, &spans, dir.path(), Some(schema_a)).unwrap();
        assert!(!hit_a1);
        assert_eq!(rec_a1.fields["invoice_number"], "INV-100");

        let (rec_b1, _, _, hit_b1) =
            extract_from_spans_with_schema(&host, &spans, dir.path(), Some(schema_b)).unwrap();
        assert!(!hit_b1);
        assert_eq!(rec_b1.fields["total"], "$99.00");

        // Fresh host still gets a cache hit for BOTH schemas without recompiling!
        let host2 = WasmHost::new();
        let (rec_a2, _, _, hit_a2) =
            extract_from_spans_with_schema(&host2, &spans, dir.path(), Some(schema_a)).unwrap();
        assert!(hit_a2, "first schema variant should hit disk cache");
        assert_eq!(rec_a2.fields["invoice_number"], "INV-100");

        let (rec_b2, _, _, hit_b2) =
            extract_from_spans_with_schema(&host2, &spans, dir.path(), Some(schema_b)).unwrap();
        assert!(hit_b2, "second schema variant should hit disk cache");
        assert_eq!(rec_b2.fields["total"], "$99.00");
    }

    #[test]
    fn precompile_cache_dir_warms_host_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let host = WasmHost::new();
        let spans = vec![
            optimus_core::TextSpan {
                text: "Total:".into(),
                x0: 50.0,
                y0: 700.0,
                x1: 100.0,
                y1: 712.0,
                page: Some(1),
                font_size: 12.0,
                is_bold: false,
                is_italic: false,
            },
            optimus_core::TextSpan {
                text: "$10.00".into(),
                x0: 150.0,
                y0: 700.0,
                x1: 200.0,
                y1: 712.0,
                page: Some(1),
                font_size: 12.0,
                is_bold: false,
                is_italic: false,
            },
        ];
        let (_, _, layout_id, _) = extract_from_spans(&host, &spans, dir.path()).unwrap();

        let fresh = WasmHost::new();
        assert!(!fresh.is_cached(&layout_id));
        let count = fresh.precompile_cache_dir(dir.path());
        assert_eq!(count, 1);
        assert!(fresh.is_cached(&layout_id));
    }

    #[test]
    fn tier1_plan_matches_wasm_on_seed_and_holdout_fixtures() {
        let fixtures = Path::new("../optimus-core/tests/fixtures");
        if !fixtures.join("invoice.pdf").exists() || !fixtures.join("statement.pdf").exists() {
            return;
        }
        for (seed, holdout) in [
            ("invoice.pdf", "invoice_holdout.pdf"),
            ("statement.pdf", "statement_holdout.pdf"),
        ] {
            let seed_spans = optimus_core::extract_spans(fixtures.join(seed)).unwrap();
            let holdout_spans = optimus_core::extract_spans(fixtures.join(holdout)).unwrap();
            let schema = optimus_agent::discover_schema_from_spans(&seed_spans);
            let dir = tempfile::tempdir().unwrap();
            let host = WasmHost::new();

            let (seed_record, _, layout_id, hit) =
                extract_from_spans_with_schema(&host, &seed_spans, dir.path(), Some(&schema))
                    .unwrap();
            assert!(!hit, "first extraction for {seed} compiles cold");

            // The published plan must exist, be schema/wasm-bound, and exactly
            // match raw WASM on both the onboarding seed and changed-value holdout.
            let wasm = std::fs::read(dir.path().join(format!("{layout_id}.wasm"))).unwrap();
            let plan = optimus_agent::load_verified_plan(&layout_id, dir.path(), &schema, &wasm)
                .expect("verified Tier-1 plan should be published for fixture schema");
            let graph = optimus_core::build_spatial_graph(&seed_spans);
            let flat_graph = optimus_agent::serialize_flat_graph(&graph);
            let raw = host
                .execute_extraction(&layout_id, &wasm, &flat_graph)
                .unwrap();
            let (raw_record, _) = parse_extracted_with_confidence(&raw).unwrap();
            assert_eq!(seed_record.fields, raw_record.fields);
            assert_eq!(plan.evaluate_spatial(&graph).len(), raw_record.fields.len());

            let (holdout_record, _, holdout_layout, holdout_hit) =
                extract_from_spans_with_schema(&host, &holdout_spans, dir.path(), Some(&schema))
                    .unwrap();
            assert_eq!(holdout_layout, layout_id);
            assert!(
                holdout_hit,
                "holdout {holdout} must reuse the cached extractor"
            );
            let holdout_graph = optimus_core::build_spatial_graph(&holdout_spans);
            let raw_holdout = host
                .execute_extraction(
                    &layout_id,
                    &wasm,
                    &optimus_agent::serialize_flat_graph(&holdout_graph),
                )
                .unwrap();
            let (raw_holdout_record, _) = parse_extracted_with_confidence(&raw_holdout).unwrap();
            assert_eq!(
                holdout_record.fields, raw_holdout_record.fields,
                "plan output must match WASM on holdout {holdout}"
            );

            // Fresh host warm path exercises memory-cached plan + disk signature.
            let fresh = WasmHost::new();
            let (again, _, _, again_hit) =
                extract_from_spans_with_schema(&fresh, &seed_spans, dir.path(), Some(&schema))
                    .unwrap();
            assert!(again_hit);
            assert_eq!(again.fields, raw_record.fields);
        }
    }
}
