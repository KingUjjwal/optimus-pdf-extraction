use anyhow::Result;
use std::path::Path;

#[tracing::instrument(level = "info", skip_all, fields(path = %path.display()))]
pub fn extract_single(path: &Path, cache: &Path, format: &str) -> Result<()> {
    let spans = optimus_core::extract_spans(path)?;
    let host = optimus_runtime::WasmHost::new();
    let (record, layout_id, _was_cached) = {
        let (record, _confidence, layout_id, was_cached) =
            optimus_runtime::extract_from_spans(&host, &spans, cache)?;
        (record, layout_id, was_cached)
    };
    eprintln!("Layout ID: {}", optimus_agent::display_id(&layout_id));

    match format {
        "arrow" => {
            let field_names: Vec<&str> = record.fields.keys().map(|k| k.as_str()).collect();
            let record_value = serde_json::to_value(&record.fields)?;
            let batch = optimus_runtime::build_dynamic_arrow_batch(&[record_value], &field_names)?;

            let mut writer =
                arrow::ipc::writer::FileWriter::try_new(std::io::stdout(), &batch.schema())?;
            writer.write(&batch)?;
            writer.finish()?;
        }
        _ => println!("{}", serde_json::to_string(&record)?),
    }

    Ok(())
}

#[tracing::instrument(level = "info", skip_all, fields(input = %input.display(), output = %output.display()))]
pub fn batch_extract(input: &Path, output: &Path, cache: &Path) -> Result<()> {
    use std::fs;
    let mut pdf_paths = Vec::new();
    for entry in fs::read_dir(input)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "pdf") {
            pdf_paths.push(path);
        }
    }

    eprintln!("Found {} PDFs in {}", pdf_paths.len(), input.display());
    let path_refs: Vec<&Path> = pdf_paths.iter().map(|p| p.as_path()).collect();
    let summary = optimus_runtime::process_pdfs_summary(&path_refs, cache);

    eprintln!(
        "Done: {} success, {} failed",
        summary.success,
        summary.failed.len()
    );
    for f in &summary.failed {
        eprintln!("  FAIL [{}]: {} — {}", f.stage, f.path.display(), f.error);
    }

    // Union every field across all records (sorted). Deriving the schema from
    // `records[0]` alone silently dropped fields that appear only in later,
    // differently-shaped documents.
    let batch = optimus_runtime::build_arrow_record_batch(&summary.records)?;

    let out_file = fs::File::create(output)?;
    let mut writer = arrow::ipc::writer::FileWriter::try_new(out_file, &batch.schema())?;
    writer.write(&batch)?;
    writer.finish()?;

    eprintln!("Arrow IPC written to {}", output.display());
    Ok(())
}

pub fn cache_list(cache: &Path) -> Result<()> {
    if let Ok(db) = optimus_router::LayoutDb::open(cache) {
        for id in db.list_layouts() {
            // Never echo ids that could not be joined into a path (e.g. a
            // corrupted DB entry).
            if optimus_router::is_valid_layout_id(&id) {
                println!("{}", id);
            }
        }
    } else {
        println!("No cache found at {}", cache.display());
    }
    Ok(())
}

pub fn cache_clear(cache: &Path) -> Result<()> {
    if let Ok(db) = optimus_router::LayoutDb::open(cache) {
        for id in db.list_layouts() {
            db.remove(&id)?;
        }
    }
    let _ = std::fs::remove_dir_all(cache);
    println!("Cache cleared: {}", cache.display());
    Ok(())
}

#[tracing::instrument(level = "info", skip_all, fields(layout_id = %layout_id))]
pub fn cache_delete(layout_id: &str, cache: &Path) -> Result<()> {
    // Validate before joining into a path: an unvalidated id (e.g. `..\..\x`)
    // would let `remove_dir_all` delete an arbitrary directory.
    if !optimus_router::is_valid_layout_id(layout_id) {
        anyhow::bail!("invalid layout id: {}", layout_id);
    }
    if let Ok(db) = optimus_router::LayoutDb::open(cache) {
        let _ = db.remove(layout_id);
    }
    let artifact_dir = cache.join(layout_id);
    let _ = std::fs::remove_dir_all(&artifact_dir);
    let wasm_path = cache.join(format!("{}.wasm", layout_id));
    let _ = std::fs::remove_file(&wasm_path);

    println!("Deleted cache entry for layout: {}", layout_id);
    Ok(())
}

pub fn generate_grid(path: &Path, format: &str) -> Result<()> {
    let spans = optimus_core::extract_spans(path)?;
    let grid_format = match format.to_lowercase().as_str() {
        "markdown" => optimus_core::GridFormat::MarkdownTable,
        _ => optimus_core::GridFormat::Ascii,
    };

    let grid_str = optimus_core::generate_ascii_grid_with_config(
        &spans,
        optimus_core::GridConfig::default(),
        grid_format,
    );

    println!("{}", grid_str);
    Ok(())
}

#[tracing::instrument(level = "info", skip_all)]
pub fn ingest(input: &Path, cache: &Path) -> Result<()> {
    use std::fs;
    let mut pdf_paths = Vec::new();
    for entry in fs::read_dir(input)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "pdf") {
            pdf_paths.push(path);
        }
    }

    eprintln!(
        "Ingesting {} PDFs from {}",
        pdf_paths.len(),
        input.display()
    );
    let db = optimus_router::LayoutDb::open(cache)?;

    let mut new_layouts = 0;
    for path in pdf_paths {
        if let Ok(spans) = optimus_core::extract_spans(&path) {
            let layout_id = optimus_router::calculate_layout_id(&spans);
            if !optimus_router::is_layout_cached_with_db(&layout_id, &db, cache) {
                let graph = optimus_core::build_spatial_graph(spans);
                let core_spans: Vec<_> = graph.nodes.iter().map(|n| n.span.clone()).collect();
                let schema = optimus_agent::discover_schema_from_spans(&core_spans);
                if optimus_agent::compile_extraction_logic(&layout_id, &graph, &schema, cache)
                    .is_ok()
                {
                    // Store the actual module, not a placeholder: sled is the
                    // repair source when a `.wasm` file goes missing, and a
                    // placeholder would be written back as a corrupt module.
                    match std::fs::read(cache.join(format!("{}.wasm", layout_id))) {
                        Ok(bytes) => {
                            let _ = db.store(&layout_id, &bytes);
                        }
                        Err(e) => eprintln!(
                            "  WARN {}: compiled but wasm unreadable ({}); not stored in sled",
                            optimus_agent::display_id(&layout_id),
                            e
                        ),
                    }
                    new_layouts += 1;
                }
            }
        }
    }

    eprintln!("Ingestion complete. {} new layouts cached.", new_layouts);
    Ok(())
}

pub fn status(cache: &Path) -> Result<()> {
    let db = optimus_router::LayoutDb::open(cache)?;
    let all_layouts = db.list_layouts();
    let total_in_db = all_layouts.len();
    // Filter before joining ids into filesystem paths: an unvalidated id (e.g.
    // `..\..\x`) must never be used for a cache lookup.
    let layouts: Vec<String> = all_layouts
        .into_iter()
        .filter(|id| optimus_router::is_valid_layout_id(id))
        .collect();
    if layouts.len() != total_in_db {
        eprintln!("Ignoring invalid layout ids in the cache DB");
    }
    println!("Cache directory: {}", cache.display());
    println!("Total cached layouts: {}", layouts.len());

    for id in layouts {
        let wasm_path = cache.join(format!("{}.wasm", id));
        let size = std::fs::metadata(&wasm_path).map(|m| m.len()).unwrap_or(0);
        println!("  - {}: {} bytes", optimus_agent::display_id(&id), size);
    }
    Ok(())
}

#[tracing::instrument(level = "info", skip_all, fields(count))]
pub fn benchmark(count: usize, cache: &Path) -> Result<()> {
    use std::time::Instant;

    if count == 0 {
        return Err(anyhow::anyhow!("--count must be greater than 0"));
    }
    let db = optimus_router::LayoutDb::open(cache)?;
    let layouts = db.list_layouts();
    if layouts.is_empty() {
        return Err(anyhow::anyhow!("No layouts in cache. Run ingest first."));
    }

    let host = optimus_runtime::WasmHost::new();
    let mut wasm_modules = std::collections::HashMap::new();
    let flat_graph = "mock|graph|data\n".to_string(); // Mock flat graph

    for id in &layouts {
        let wasm_path = cache.join(format!("{}.wasm", id));
        match std::fs::read(&wasm_path) {
            Ok(bytes) => {
                let _ = host.precompile(id, &bytes);
                wasm_modules.insert(id.clone(), bytes);
            }
            Err(e) => eprintln!("  SKIP {}: cannot read wasm: {}", id, e),
        }
    }
    if wasm_modules.is_empty() {
        return Err(anyhow::anyhow!(
            "No readable .wasm modules in cache. Run ingest/compile first."
        ));
    }
    let bench_layouts: Vec<&String> = wasm_modules.keys().collect();

    eprintln!(
        "Benchmarking {} iterations across {} layouts...",
        count,
        bench_layouts.len()
    );
    let mut latencies = Vec::with_capacity(count);
    let mut failures = 0usize;
    let start = Instant::now();

    for i in 0..count {
        let idx = i % bench_layouts.len();
        let layout_id: &str = bench_layouts[idx];
        let bytes: &[u8] = &wasm_modules[layout_id];

        let iter_start = Instant::now();
        match host.execute_extraction(layout_id, bytes, &flat_graph) {
            Ok(_) => latencies.push(iter_start.elapsed().as_micros()),
            Err(_) => failures += 1,
        }
    }
    if latencies.is_empty() {
        return Err(anyhow::anyhow!("all {} benchmark runs failed", failures));
    }

    let total_time = start.elapsed();
    latencies.sort_unstable();
    let n = latencies.len();

    let p50 = latencies[n / 2];
    let p95 = latencies[((n as f64 * 0.95) as usize).min(n - 1)];
    let p99 = latencies[((n as f64 * 0.99) as usize).min(n - 1)];
    let avg = latencies.iter().copied().sum::<u128>() as f64 / n as f64;
    let docs_per_sec = n as f64 / total_time.as_secs_f64();

    println!("--- Benchmark Results ---");
    println!("Total time: {:.2?}", total_time);
    println!("Throughput: {:.2} docs/sec", docs_per_sec);
    println!("Avg Latency: {:.2} µs", avg);
    println!("p50 Latency: {} µs", p50);
    println!("p95 Latency: {} µs", p95);
    println!("p99 Latency: {} µs", p99);
    if failures > 0 {
        println!("Failed runs: {} (excluded from latency stats)", failures);
    }

    Ok(())
}

use notify::event::AccessKind;
use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::sync::mpsc::channel;

#[tracing::instrument(level = "info", skip_all, fields(dir = %dir.display()))]
pub fn watch(dir: &Path, cache: &Path) -> Result<()> {
    let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let r = running.clone();
    ctrlc::set_handler(move || {
        eprintln!("\nShutting down watcher...");
        r.store(false, std::sync::atomic::Ordering::SeqCst);
    })?;

    println!("Watching directory for new PDFs: {}", dir.display());
    println!("Press Ctrl+C to stop.");
    let (tx, rx) = channel();

    let mut watcher = notify::recommended_watcher(tx)?;
    watcher.watch(dir, RecursiveMode::Recursive)?;

    // A single file copy commonly emits both `Create` and `Access(Close)`, and
    // some editors emit several events. Process each path once per session so we
    // don't extract (and recompile) the same PDF multiple times.
    let mut processed: std::collections::HashSet<std::path::PathBuf> =
        std::collections::HashSet::new();

    while running.load(std::sync::atomic::Ordering::SeqCst) {
        match rx.recv_timeout(std::time::Duration::from_millis(500)) {
            Ok(res) => match res {
                Ok(Event {
                    kind: EventKind::Access(AccessKind::Close(_)),
                    paths,
                    ..
                }) => {
                    for path in paths {
                        if path.extension().is_some_and(|e| e == "pdf")
                            && processed.insert(path.clone())
                        {
                            println!("New PDF detected: {}", path.display());
                            match extract_single(&path, cache, "json") {
                                Ok(_) => println!("Successfully extracted {}", path.display()),
                                Err(e) => {
                                    eprintln!("Failed to extract {}: {}", path.display(), e);
                                    // Allow a later event for this path to retry.
                                    processed.remove(&path);
                                }
                            }
                        }
                    }
                }
                Ok(Event {
                    kind: EventKind::Create(_),
                    paths,
                    ..
                }) => {
                    for path in paths {
                        if path.extension().is_some_and(|e| e == "pdf")
                            && processed.insert(path.clone())
                        {
                            std::thread::sleep(std::time::Duration::from_millis(500));
                            println!("New PDF detected: {}", path.display());
                            match extract_single(&path, cache, "json") {
                                Ok(_) => println!("Successfully extracted {}", path.display()),
                                Err(e) => {
                                    eprintln!("Failed to extract {}: {}", path.display(), e);
                                    // Allow a later event for this path to retry.
                                    processed.remove(&path);
                                }
                            }
                        }
                    }
                }
                _ => {
                    tracing::trace!("Unhandled notify event: {:?}", res);
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    println!("Watcher stopped.");
    Ok(())
}
