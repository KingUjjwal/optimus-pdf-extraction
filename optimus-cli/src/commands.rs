use anyhow::Result;
use std::path::Path;

#[tracing::instrument(level = "info", skip_all, fields(path = %path.display()))]
pub fn extract_single(path: &Path, cache: &Path, format: &str) -> Result<()> {
    let host = optimus_runtime::WasmHost::new();
    extract_with_host(path, cache, format, &host)
}

fn extract_with_host(
    path: &Path,
    cache: &Path,
    format: &str,
    host: &optimus_runtime::WasmHost,
) -> Result<()> {
    let spans = optimus_core::extract_spans(path)?;
    let (record, layout_id, _was_cached) = {
        let (record, _confidence, layout_id, was_cached) =
            optimus_runtime::extract_from_spans(host, &spans, cache)?;
        (record, layout_id, was_cached)
    };
    eprintln!("Layout ID: {}", optimus_agent::display_id(&layout_id));

    match format.to_lowercase().as_str() {
        "arrow" => {
            let batch = optimus_runtime::build_typed_arrow_record_batch(&[record])?;

            let mut writer =
                arrow_ipc::writer::FileWriter::try_new(std::io::stdout(), &batch.schema())?;
            writer.write(&batch)?;
            writer.finish()?;
        }
        _ => {
            let sorted: std::collections::BTreeMap<_, _> = record.fields.iter().collect();
            println!("{}", serde_json::to_string(&sorted)?);
        }
    }

    Ok(())
}

/// Case-insensitive `.pdf` check: `scan.PDF` and `scan.Pdf` are PDFs too and
/// were silently skipped by exact-match extension comparisons.
fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

#[tracing::instrument(level = "info", skip_all, fields(input = %input.display(), output = %output.display()))]
pub fn batch_extract(input: &Path, output: &Path, cache: &Path) -> Result<()> {
    use std::fs;
    // Fail fast on an unwritable output location instead of extracting (and
    // possibly compiling) everything first and only then erroring.
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            anyhow::bail!("output directory does not exist: {}", parent.display());
        }
    }
    let mut pdf_paths = Vec::new();
    for entry in fs::read_dir(input)? {
        let entry = entry?;
        let path = entry.path();
        if is_pdf_path(&path) {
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
    let batch = optimus_runtime::build_typed_arrow_record_batch(&summary.records)?;

    let out_file = fs::File::create(output)?;
    let mut writer = arrow_ipc::writer::FileWriter::try_new(out_file, &batch.schema())?;
    writer.write(&batch)?;
    writer.finish()?;

    eprintln!("Arrow IPC written to {}", output.display());
    // An all-failed (or empty) batch still writes a valid empty Arrow file
    // above, but must not report success to scripts: exit non-zero.
    if summary.success == 0 {
        anyhow::bail!(
            "no PDFs extracted successfully ({} found, {} failed)",
            pdf_paths.len(),
            summary.failed.len()
        );
    }
    Ok(())
}

pub fn cache_list(cache: &Path) -> Result<()> {
    if !cache.is_dir() {
        println!("No cache found at {}", cache.display());
        return Ok(());
    }
    // `list_layouts()` scans `{cache}/*.wasm`; the disk scan adds
    // `{cache}/*/manifest.json` layouts. Partially-written artifact dirs are
    // excluded on purpose (they are still resolvable by `cache delete`).
    for id in listable_layout_ids(cache) {
        println!("{}", id);
    }
    Ok(())
}

pub fn cache_clear(cache: &Path) -> Result<()> {
    // A missing directory is the desired end state; anything else (read-only
    // cache, a file held without FILE_SHARE_DELETE) must not be reported as
    // success now that the files themselves are the cache.
    match std::fs::remove_dir_all(cache) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => anyhow::bail!("failed to clear {}: {}", cache.display(), e),
    }
    println!("Cache cleared: {}", cache.display());
    Ok(())
}

const MOCK_FLAT_GRAPH: &str = "mock|graph|data\n";

fn load_layout_manifest(cache: &Path, layout_id: &str) -> Option<optimus_agent::LayoutManifest> {
    let manifest_path = cache.join(layout_id).join("manifest.json");
    let raw = std::fs::read_to_string(&manifest_path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn benchmark_flat_graph(cache: &Path, layout_id: &str) -> String {
    load_layout_manifest(cache, layout_id)
        .map(|m| m.flat_graph)
        .unwrap_or_else(|| MOCK_FLAT_GRAPH.to_string())
}

/// Directory names in `{cache}` that are canonical layout ids, whether or not
/// they hold a `manifest.json`. A failed compile can leave `source.rs` /
/// `compile_attempts.json` behind, and those entries are still deletable by id.
/// The canonical-name filter is the path-safety property: only lowercase-hex
/// 64-char names are ever returned.
fn discover_any_layout_dirs(cache: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if optimus_router::is_valid_layout_id(&name) {
            ids.push(name);
        }
    }
    ids
}

fn discover_disk_layouts(cache: &Path) -> Vec<String> {
    discover_any_layout_dirs(cache)
        .into_iter()
        .filter(|id| cache.join(id).join("manifest.json").is_file())
        .collect()
}

fn collect_all_layout_ids(
    cache: &Path,
    db: Option<&optimus_router::LayoutDb>,
) -> (std::collections::BTreeSet<String>, usize) {
    let mut layouts = std::collections::BTreeSet::new();
    if let Some(db) = db {
        // `list_layouts` already filters non-canonical names, so every id is
        // safe to join into a path.
        for id in db.list_layouts() {
            if optimus_router::is_valid_layout_id(&id) {
                layouts.insert(id);
            }
        }
    }
    let wasm_count = layouts.len();
    for id in discover_disk_layouts(cache) {
        layouts.insert(id);
    }
    (layouts, wasm_count)
}

/// Ids `cache list` prints: layout modules plus manifest-backed layouts, sorted.
/// Deliberately narrower than `resolve_layout_id`, which also accepts
/// partially-written artifact dirs so `cache delete` can clean them up.
fn listable_layout_ids(cache: &Path) -> Vec<String> {
    let db = optimus_router::LayoutDb::open(cache).ok();
    let (layouts, _) = collect_all_layout_ids(cache, db.as_ref());
    // `BTreeSet` iteration is sorted, so the Vec inherits the order.
    layouts.into_iter().collect()
}

/// Labels for an ambiguity message. `display_id` is a fixed 16-char prefix,
/// which renders identically when candidates only differ in the tail, so fall
/// back to first-16 + last-8 for *every* shown candidate in that case.
fn ambiguity_preview(ids: &[String], limit: usize) -> String {
    let shown: Vec<&String> = ids.iter().take(limit).collect();
    let shorts: Vec<&str> = shown
        .iter()
        .map(|id| optimus_agent::display_id(id))
        .collect();
    let distinct = shorts
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
        == shorts.len();
    shown
        .iter()
        .map(|id| {
            if distinct {
                optimus_agent::display_id(id).to_string()
            } else {
                // Canonical ids are 64 ASCII hex chars, so the tail always exists.
                let tail = id.get(56..).unwrap_or(id);
                format!("{}…{}", optimus_agent::display_id(id), tail)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolve_layout_id(layout_id: &str, cache: &Path) -> Result<String> {
    if optimus_router::is_valid_layout_id(layout_id) {
        return Ok(layout_id.to_string());
    }
    let is_hex_prefix = layout_id.len() >= 8
        && layout_id.len() < 64
        && layout_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !is_hex_prefix {
        anyhow::bail!(
            "invalid layout id: {} (expected a 64-char lowercase hex id or a unique prefix of at least 8 hex chars)",
            layout_id
        );
    }
    let db = optimus_router::LayoutDb::open(cache).ok();
    // Union the wasm/manifest scans with a raw directory scan: a failed compile
    // can leave a partially-written `{cache}/{id}/` (source.rs, compile_attempts)
    // with no manifest, and such an entry is still deletable by full id.
    let (mut candidates, _) = collect_all_layout_ids(cache, db.as_ref());
    candidates.extend(discover_any_layout_dirs(cache));
    let matches: Vec<String> = candidates
        .into_iter()
        .filter(|id| id.starts_with(layout_id))
        .collect();
    match matches.len() {
        0 => anyhow::bail!("no cached layout matches prefix: {}", layout_id),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => {
            anyhow::bail!(
                "ambiguous layout id prefix: {} ({} matches: {}{}) — run 'optimus cache list' to see full ids",
                layout_id,
                n,
                ambiguity_preview(&matches, 3),
                if n > 3 { ", …" } else { "" }
            )
        }
    }
}

fn read_layout_artifacts(
    cache: &Path,
    layout_id: &str,
) -> Result<(Option<String>, Option<String>, Option<String>)> {
    let artifact_dir = cache.join(layout_id);
    let manifest = std::fs::read_to_string(artifact_dir.join("manifest.json")).ok();
    let source = std::fs::read_to_string(artifact_dir.join("source.rs")).ok();
    let plan = std::fs::read_to_string(artifact_dir.join("plan.json")).ok();
    if manifest.is_none() && source.is_none() && plan.is_none() {
        anyhow::bail!("no cached artifacts found for layout {}", layout_id);
    }
    Ok((manifest, source, plan))
}

#[tracing::instrument(level = "info", skip_all, fields(layout_id = %layout_id))]
pub fn cache_inspect(layout_id: &str, cache: &Path) -> Result<()> {
    let resolved_id = resolve_layout_id(layout_id, cache)?;
    let (manifest, source, plan) = read_layout_artifacts(cache, &resolved_id)?;

    println!("Layout ID: {}", resolved_id);
    println!("=== manifest.json ===");
    match manifest {
        Some(text) => println!("{}", text.trim_end()),
        None => println!("(missing)"),
    }
    println!("=== plan.json ===");
    match plan {
        Some(text) => println!("{}", text.trim_end()),
        None => println!("(none — extraction uses the WASM executable)"),
    }
    println!("=== source.rs ===");
    match source {
        Some(text) => println!("{}", text.trim_end()),
        None => println!("(missing)"),
    }
    Ok(())
}

/// Delete one entry's `.wasm` and then its artifact dir, reporting whether
/// anything was actually removed. `.wasm` is removed first so a failure there
/// leaves the artifact dir intact and the entry still resolvable/deletable.
fn delete_entry(layout_id: &str, cache: &Path) -> Result<bool> {
    // `resolve_layout_id` is the path-traversal gate: it only returns a
    // canonical full id or a unique hex prefix expanded to one, so an
    // unvalidated id (e.g. `..\..\x`) can never reach `remove_dir_all`.
    let resolved = resolve_layout_id(layout_id, cache)?;
    let artifact_dir = cache.join(&resolved);
    let wasm_path = cache.join(format!("{}.wasm", resolved));
    // NotFound stays tolerated so deleting an already-gone entry is idempotent.
    let mut removed_any = false;
    match std::fs::remove_file(&wasm_path) {
        Ok(()) => removed_any = true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => anyhow::bail!("failed to remove {}: {}", wasm_path.display(), e),
    }
    match std::fs::remove_dir_all(&artifact_dir) {
        Ok(()) => removed_any = true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => anyhow::bail!("failed to remove {}: {}", artifact_dir.display(), e),
    }
    Ok(removed_any)
}

#[tracing::instrument(level = "info", skip_all, fields(layout_id = %layout_id))]
pub fn cache_delete(layout_id: &str, cache: &Path) -> Result<()> {
    // Resolve once here so the message can name the full id; `delete_entry`
    // re-resolves, which short-circuits for the canonical id passed in.
    let resolved = resolve_layout_id(layout_id, cache)?;
    if delete_entry(&resolved, cache)? {
        println!("Deleted cache entry for layout: {}", resolved);
    } else {
        println!(
            "No cache entry for layout: {} (nothing to delete)",
            resolved
        );
    }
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

/// True when `layout_id` can be reused as-is: the module file exists, its
/// manifest passes the cache-version gate, and `wasm_blake3` binds those exact
/// bytes. A torn pair (module and manifest written at different times, e.g. a
/// failed recompile) must be recompiled, not reported as cached.
fn cached_module_is_current(layout_id: &str, cache: &Path) -> bool {
    if !optimus_router::is_valid_layout_id(layout_id) {
        return false;
    }
    // Read the module once; only the binding check consumes these bytes
    // (compilation is the sole writer, so there is no copy to hold on to).
    let wasm_path = cache.join(format!("{}.wasm", layout_id));
    match std::fs::read(&wasm_path) {
        Ok(bytes) if bytes.starts_with(b"\0asm\x01\0\0\0") => {
            optimus_agent::read_bound_manifest(layout_id, cache, &bytes).is_ok()
        }
        Ok(_) => false,
        Err(_) => false,
    }
}

#[tracing::instrument(level = "info", skip_all)]
pub fn ingest(input: &Path, cache: &Path) -> Result<()> {
    use std::fs;
    let mut pdf_paths = Vec::new();
    for entry in fs::read_dir(input)? {
        let entry = entry?;
        let path = entry.path();
        if is_pdf_path(&path) {
            pdf_paths.push(path);
        }
    }

    eprintln!(
        "Ingesting {} PDFs from {}",
        pdf_paths.len(),
        input.display()
    );

    let mut new_layouts = 0usize;
    let mut failed = 0usize;
    for path in pdf_paths {
        let spans = match optimus_core::extract_spans(&path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("  FAIL {}: {}", path.display(), e);
                failed += 1;
                continue;
            }
        };
        let layout_id = optimus_router::calculate_layout_id(&spans);
        // A torn `.wasm`/manifest pair must be recompiled instead of being
        // reported as cached, so the gate also binds the module bytes.
        if !cached_module_is_current(&layout_id, cache) {
            let graph = optimus_core::build_spatial_graph(spans);
            let core_spans: Vec<_> = graph.nodes.iter().map(|n| n.span.clone()).collect();
            let schema = optimus_agent::discover_schema_from_spans(&core_spans);
            match optimus_agent::compile_extraction_logic(&layout_id, &graph, &schema, cache) {
                Ok(_) => {
                    // `compile_extraction_logic` is the sole writer of
                    // `{cache}/{layout_id}.wasm` (atomically), so there is no
                    // second copy to store.
                    new_layouts += 1;
                }
                Err(e) => {
                    eprintln!("  FAIL {}: {}", optimus_agent::display_id(&layout_id), e);
                    failed += 1;
                }
            }
        }
    }

    if failed > 0 {
        eprintln!(
            "Ingestion complete. {} new layouts cached, {} failed.",
            new_layouts, failed
        );
    } else {
        eprintln!("Ingestion complete. {} new layouts cached.", new_layouts);
    }
    Ok(())
}

#[tracing::instrument(level = "info", skip_all)]
pub fn status(cache: &Path) -> Result<()> {
    if !cache.is_dir() {
        println!("No cache found at {}", cache.display());
        return Ok(());
    }
    let db = optimus_router::LayoutDb::open(cache)?;
    let (layouts, wasm_count) = collect_all_layout_ids(cache, Some(&db));
    let manifest_only = layouts.len().saturating_sub(wasm_count);

    println!("Cache directory: {}", cache.display());
    if manifest_only > 0 {
        println!(
            "Total cached layouts: {} (wasm: {}, manifest-only: {})",
            layouts.len(),
            wasm_count,
            manifest_only
        );
    } else {
        println!("Total cached layouts: {}", layouts.len());
    }

    for id in layouts {
        let wasm_path = cache.join(format!("{}.wasm", id));
        let size = std::fs::metadata(&wasm_path).map(|m| m.len()).unwrap_or(0);
        let artifact_dir = cache.join(&id);
        let manifest_exists = artifact_dir.join("manifest.json").is_file();
        let source_exists = artifact_dir.join("source.rs").is_file();
        let plan_exists = artifact_dir.join("plan.json").is_file();
        let (model, version) = match load_layout_manifest(cache, &id) {
            Some(m) => (m.model, format!("v{}", m.cache_version)),
            None => ("-".to_string(), "?".to_string()),
        };
        // Distinguish "no manifest file" from "manifest file is corrupt":
        // the latter needs a recompile/delete, the former is a wasm-only entry.
        let manifest_label = if !manifest_exists {
            "no"
        } else if model == "-" {
            "unparseable"
        } else {
            "yes"
        };
        println!(
            "  - {}: {} bytes | model={} | cache={} | manifest={} | plan={} | source={}",
            optimus_agent::display_id(&id),
            size,
            model,
            version,
            manifest_label,
            if plan_exists { "tier-1" } else { "no" },
            if source_exists { "yes" } else { "no" },
        );
    }
    Ok(())
}

#[tracing::instrument(level = "info", skip_all, fields(count))]
pub fn benchmark(count: usize, cache: &Path) -> Result<()> {
    use std::time::Instant;

    if count == 0 {
        return Err(anyhow::anyhow!("--count must be greater than 0"));
    }
    if !cache.is_dir() {
        return Err(anyhow::anyhow!(
            "No cache found at {}. Run ingest first.",
            cache.display()
        ));
    }
    let db = optimus_router::LayoutDb::open(cache)?;
    let (layouts, _) = collect_all_layout_ids(cache, Some(&db));
    if layouts.is_empty() {
        return Err(anyhow::anyhow!("No layouts in cache. Run ingest first."));
    }

    let host = optimus_runtime::WasmHost::new();
    let mut bench_graphs = std::collections::HashMap::new();

    for id in &layouts {
        let wasm_path = cache.join(format!("{}.wasm", id));
        match std::fs::read(&wasm_path) {
            Ok(bytes) => {
                // Never benchmark bytes the manifest does not vouch for: a torn
                // `.wasm`/manifest pair must be recompiled first.
                if !optimus_agent::manifest_wasm_matches(id, cache, &bytes) {
                    eprintln!("  SKIP {}: cached module does not match its manifest", id);
                    continue;
                }
                if let Err(e) = host.precompile(id, &bytes) {
                    eprintln!("  SKIP {}: precompile failed: {}", id, e);
                    continue;
                }
                let flat_graph = benchmark_flat_graph(cache, id);
                bench_graphs.insert(id.clone(), flat_graph);
            }
            Err(e) => eprintln!("  SKIP {}: cannot read wasm: {}", id, e),
        }
    }
    if bench_graphs.is_empty() {
        return Err(anyhow::anyhow!(
            "No readable .wasm modules in cache. Run ingest/compile first."
        ));
    }
    let bench_layouts: Vec<&String> = bench_graphs.keys().collect();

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
        let flat_graph = &bench_graphs[layout_id];

        let iter_start = Instant::now();
        match host.execute_cached(layout_id, flat_graph) {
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
    // Reject missing paths and plain files up front: `notify` happily watches
    // a file, which turned `--dir some.pdf` into a silent forever-hang.
    if !dir.is_dir() {
        anyhow::bail!(
            "watch directory does not exist or is not a directory: {}",
            dir.display()
        );
    }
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
    let host = std::sync::Arc::new(optimus_runtime::WasmHost::new());

    // Bounded session history keyed by (path, len, modified) prevents unbounded
    // growth while allowing modified files to re-extract. Debounce `Create`
    // events without sleeping on the notify loop.
    const MAX_TRACKED_PATHS: usize = 10_000;
    const CREATE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(350);
    let mut processed: std::collections::HashMap<
        std::path::PathBuf,
        (u64, Option<std::time::SystemTime>),
    > = std::collections::HashMap::new();
    let mut processed_order: std::collections::VecDeque<std::path::PathBuf> =
        std::collections::VecDeque::new();
    let mut pending_create: std::collections::HashMap<std::path::PathBuf, std::time::Instant> =
        std::collections::HashMap::new();

    let file_sig = |path: &Path| -> Option<(u64, Option<std::time::SystemTime>)> {
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.len(), meta.modified().ok()))
    };

    let mut process_pdf = |path: &Path| {
        let Some(sig) = file_sig(path) else {
            return;
        };
        if processed.get(path) == Some(&sig) {
            return;
        }
        println!("New PDF detected: {}", path.display());
        match extract_with_host(path, cache, "json", &host) {
            Ok(_) => {
                println!("Successfully extracted {}", path.display());
                if !processed.contains_key(path) {
                    if processed_order.len() >= MAX_TRACKED_PATHS {
                        if let Some(evict) = processed_order.pop_front() {
                            processed.remove(&evict);
                        }
                    }
                    processed_order.push_back(path.to_path_buf());
                }
                processed.insert(path.to_path_buf(), sig);
            }
            Err(e) => {
                eprintln!("Failed to extract {}: {}", path.display(), e);
            }
        }
    };

    while running.load(std::sync::atomic::Ordering::SeqCst) {
        match rx.recv_timeout(std::time::Duration::from_millis(150)) {
            Ok(res) => match res {
                Ok(Event {
                    kind: EventKind::Access(AccessKind::Close(_)),
                    paths,
                    ..
                }) => {
                    for path in paths {
                        if is_pdf_path(&path) {
                            pending_create.remove(&path);
                            process_pdf(&path);
                        }
                    }
                }
                Ok(Event {
                    kind: EventKind::Create(_),
                    paths,
                    ..
                }) => {
                    let ready_at = std::time::Instant::now() + CREATE_DEBOUNCE;
                    for path in paths {
                        if is_pdf_path(&path) {
                            pending_create.entry(path).or_insert(ready_at);
                        }
                    }
                }
                _ => {
                    tracing::trace!("Unhandled notify event: {:?}", res);
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if !pending_create.is_empty() {
            let now = std::time::Instant::now();
            let due: Vec<std::path::PathBuf> = pending_create
                .iter()
                .filter(|&(_, at)| *at <= now)
                .map(|(p, _)| p.clone())
                .collect();
            for path in due {
                pending_create.remove(&path);
                process_pdf(&path);
            }
        }
    }

    println!("Watcher stopped.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempCacheDir(std::path::PathBuf);

    impl TempCacheDir {
        fn new(label: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "optimus_cli_test_{}_{}_{}",
                label,
                std::process::id(),
                n
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempCacheDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes a manifest, optionally binding it to `.wasm` bytes the way
    /// `compiler.rs` does (the hash lives in the JSON only, never in the struct).
    fn write_manifest_with_binding(
        cache: &Path,
        layout_id: &str,
        flat_graph: &str,
        model: &str,
        wasm_blake3: Option<&str>,
    ) {
        let dir = cache.join(layout_id);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = optimus_agent::LayoutManifest {
            layout_id: layout_id.to_string(),
            schema: "{}".to_string(),
            flat_graph: flat_graph.to_string(),
            model: model.to_string(),
            compile_attempts: 1,
            extraction_attempts: 1,
            llm_fix_count: 0,
            token_usage: optimus_agent::TokenUsage::default(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            cache_version: optimus_agent::CACHE_VERSION,
        };
        let mut value = serde_json::to_value(&manifest).unwrap();
        if let Some(hash) = wasm_blake3 {
            value["wasm_blake3"] = serde_json::json!(hash);
        }
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&value).unwrap(),
        )
        .unwrap();
    }

    fn write_manifest(cache: &Path, layout_id: &str, flat_graph: &str, model: &str) {
        write_manifest_with_binding(cache, layout_id, flat_graph, model, None);
    }

    /// The eight-byte WASM header `is_layout_cached` accepts, plus the BLAKE3
    /// digest of exactly those bytes (`\0asm\x01\0\0\0`).
    const WASM_STUB: &[u8] = b"\0asm\x01\0\0\0";
    const WASM_STUB_BLAKE3: &str =
        "0d66d411a21e80d93afa1487b002a1867432c04ba1d08dc790d259639f6a69c4";

    #[test]
    fn cached_module_is_current_binds_the_wasm_bytes() {
        let dir = TempCacheDir::new("module_binding");
        let id = "1".repeat(64);
        std::fs::write(dir.0.join(format!("{}.wasm", id)), WASM_STUB).unwrap();

        // No manifest: a module alone is not a cache hit.
        assert!(!cached_module_is_current(&id, &dir.0));

        // Manifest bound to different bytes: a torn pair must be recompiled.
        write_manifest_with_binding(&dir.0, &id, "g\n", "heuristic", Some(&"0".repeat(64)));
        assert!(!cached_module_is_current(&id, &dir.0));

        // Manifest bound to exactly these bytes: hit.
        write_manifest_with_binding(&dir.0, &id, "g\n", "heuristic", Some(WASM_STUB_BLAKE3));
        assert!(cached_module_is_current(&id, &dir.0));
    }

    #[test]
    fn cached_module_is_current_requires_the_module_file() {
        let dir = TempCacheDir::new("module_binding_missing_wasm");
        let id = "2".repeat(64);
        // Manifest (even correctly bound) without the module is a miss.
        write_manifest_with_binding(&dir.0, &id, "g\n", "heuristic", Some(&"0".repeat(64)));
        assert!(!cached_module_is_current(&id, &dir.0));
    }

    #[test]
    fn benchmark_flat_graph_reads_manifest_and_falls_back() {
        let dir = TempCacheDir::new("bench_manifest");
        let id_with_manifest = "a".repeat(64);
        let id_missing = "b".repeat(64);
        let expected_graph = "Invoice|None|INV-1|None|None|10|20|30|40\n";
        write_manifest(&dir.0, &id_with_manifest, expected_graph, "heuristic");

        assert_eq!(
            benchmark_flat_graph(&dir.0, &id_with_manifest),
            expected_graph
        );
        assert_eq!(benchmark_flat_graph(&dir.0, &id_missing), MOCK_FLAT_GRAPH);
    }

    #[test]
    fn discover_disk_layouts_ignores_invalid_and_incomplete_dirs() {
        let dir = TempCacheDir::new("discover_disk");
        let valid_id = "c".repeat(64);
        let no_manifest_id = "d".repeat(64);

        write_manifest(&dir.0, &valid_id, "g\n", "heuristic");
        std::fs::create_dir_all(dir.0.join(&no_manifest_id)).unwrap();
        std::fs::create_dir_all(dir.0.join("not-a-valid-id")).unwrap();

        let found = discover_disk_layouts(&dir.0);
        assert_eq!(found, vec![valid_id]);
    }

    #[test]
    fn resolve_layout_id_supports_full_and_prefix_and_rejects_traversal() {
        let dir = TempCacheDir::new("resolve_id");
        let id1 = format!("{}11", "a".repeat(62));
        let id2 = format!("{}22", "b".repeat(62));
        write_manifest(&dir.0, &id1, "g1\n", "heuristic");
        write_manifest(&dir.0, &id2, "g2\n", "heuristic");

        assert_eq!(resolve_layout_id(&id1, &dir.0).unwrap(), id1);
        assert_eq!(resolve_layout_id(&id1[..16], &dir.0).unwrap(), id1);
        assert!(resolve_layout_id("../../etc/passwd", &dir.0).is_err());
        assert!(resolve_layout_id("deadbeefcafe", &dir.0).is_err());

        // A canonical full id short-circuits before the cache is scanned, so it
        // resolves even against an empty cache directory.
        let empty = TempCacheDir::new("resolve_empty");
        assert!(resolve_layout_id(&"f".repeat(64), &empty.0).is_ok());
    }

    #[test]
    fn resolve_layout_id_finds_partially_written_artifact_dirs() {
        // A failed compile can leave `{cache}/{id}/source.rs` with no manifest.
        // It must still be reachable by prefix so `cache delete <prefix>` works.
        let dir = TempCacheDir::new("resolve_partial");
        let id = "9".repeat(64);
        let artifact_dir = dir.0.join(&id);
        std::fs::create_dir_all(&artifact_dir).unwrap();
        std::fs::write(artifact_dir.join("source.rs"), "pub fn extract() {}").unwrap();

        assert_eq!(resolve_layout_id(&id[..16], &dir.0).unwrap(), id);

        cache_delete(&id[..16], &dir.0).unwrap();
        assert!(
            !artifact_dir.exists(),
            "prefix delete left the partial artifact dir behind"
        );
    }

    #[test]
    fn cache_inspect_and_status_succeed_with_disk_and_wasm_layouts() {
        let dir = TempCacheDir::new("inspect_status");
        let id_disk = "e".repeat(64);
        let id_wasm = "f".repeat(64);

        // Manifest/source artifacts only (no `.wasm`): discovered by the
        // `{cache_dir}/*/manifest.json` scan.
        write_manifest(&dir.0, &id_disk, "disk|graph\n", "gpt-4o");
        std::fs::write(
            dir.0.join(&id_disk).join("source.rs"),
            "pub fn extract() {}",
        )
        .unwrap();

        // Writable module only (no artifact dir): discovered by the
        // `{cache_dir}/*.wasm` scan.
        std::fs::write(dir.0.join(format!("{}.wasm", id_wasm)), b"\0asm\x01\0\0\0").unwrap();

        // The union must contain both shapes and count only the real module.
        let db = optimus_router::LayoutDb::open(&dir.0).unwrap();
        let (ids, wasm_count) = collect_all_layout_ids(&dir.0, Some(&db));
        assert!(ids.contains(&id_disk), "manifest-only layout missing");
        assert!(ids.contains(&id_wasm), "wasm-only layout missing");
        assert_eq!(wasm_count, 1, "only the .wasm entry counts as a module");

        status(&dir.0).unwrap();
        cache_inspect(&id_disk[..16], &dir.0).unwrap();
        cache_inspect(&id_disk, &dir.0).unwrap();
    }

    #[test]
    fn cache_delete_accepts_a_unique_prefix() {
        let dir = TempCacheDir::new("delete_prefix");
        let id = "a".repeat(64);
        let bystander = "b".repeat(64);
        let wasm_path = dir.0.join(format!("{}.wasm", id));
        write_manifest(&dir.0, &id, "g\n", "heuristic");
        std::fs::write(&wasm_path, b"\0asm\x01\0\0\0").unwrap();

        // An unrelated layout must survive a prefix delete (selective delete).
        let bystander_wasm = dir.0.join(format!("{}.wasm", bystander));
        write_manifest(&dir.0, &bystander, "g2\n", "heuristic");
        std::fs::write(&bystander_wasm, b"\0asm\x01\0\0\0").unwrap();

        cache_delete(&id[..16], &dir.0).unwrap();

        assert!(!wasm_path.exists(), "prefix delete left the .wasm behind");
        assert!(
            !dir.0.join(&id).exists(),
            "prefix delete left the artifact dir behind"
        );
        assert!(bystander_wasm.is_file(), "unrelated .wasm was deleted");
        assert!(
            dir.0.join(&bystander).is_dir(),
            "unrelated artifact dir was deleted"
        );
    }

    #[test]
    fn cache_delete_rejects_ambiguous_prefix() {
        let dir = TempCacheDir::new("delete_ambiguous");
        // These ids share their first 56 chars and differ only in the last 8,
        // so an 8-char prefix delete cannot pick between them.
        let id1 = format!("{}{}", "a".repeat(56), "1".repeat(8));
        let id2 = format!("{}{}", "a".repeat(56), "2".repeat(8));
        write_manifest(&dir.0, &id1, "g1\n", "heuristic");
        write_manifest(&dir.0, &id2, "g2\n", "heuristic");
        let wasm1 = dir.0.join(format!("{}.wasm", id1));
        let wasm2 = dir.0.join(format!("{}.wasm", id2));
        std::fs::write(&wasm1, b"\0asm\x01\0\0\0").unwrap();
        std::fs::write(&wasm2, b"\0asm\x01\0\0\0").unwrap();

        let err = cache_delete(&id1[..8], &dir.0).unwrap_err().to_string();
        assert!(
            err.contains("ambiguous"),
            "expected an ambiguous-prefix error, got: {err}"
        );
        // Both ids share their 16-char `display_id` prefix, so the message must
        // fall back to first-16 + last-8 for every candidate to stay useful.
        let preview1 = format!("{}…{}", &id1[..16], &id1[56..]);
        let preview2 = format!("{}…{}", &id2[..16], &id2[56..]);
        assert_ne!(preview1, preview2, "previews must be distinct by design");
        assert!(
            err.contains(&preview1) && err.contains(&preview2),
            "ambiguous previews are not distinguishable: {err}"
        );
        assert!(
            err.contains("optimus cache list"),
            "ambiguity error is not actionable: {err}"
        );
        // An ambiguous delete must not remove any candidate.
        assert!(dir.0.join(&id1).is_dir());
        assert!(dir.0.join(&id2).is_dir());
        assert!(wasm1.is_file(), "ambiguous prefix removed a .wasm");
        assert!(wasm2.is_file(), "ambiguous prefix removed a .wasm");
    }

    #[test]
    fn cache_delete_rejects_ambiguous_mixed_shapes() {
        // One candidate is `.wasm`-only, the other is manifest-only. Both scans
        // must feed prefix resolution, otherwise the delete would silently pick
        // whichever shape happened to be enumerated.
        let dir = TempCacheDir::new("delete_ambiguous_mixed");
        let wasm_only = format!("{}{}", "c".repeat(56), "1".repeat(8));
        let manifest_only = format!("{}{}", "c".repeat(56), "2".repeat(8));
        let wasm_path = dir.0.join(format!("{}.wasm", wasm_only));
        std::fs::write(&wasm_path, b"\0asm\x01\0\0\0").unwrap();
        write_manifest(&dir.0, &manifest_only, "g\n", "heuristic");

        let err = cache_delete(&wasm_only[..8], &dir.0)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ambiguous"),
            "expected an ambiguous-prefix error, got: {err}"
        );
        assert!(wasm_path.is_file(), "ambiguous prefix removed the .wasm");
        assert!(
            dir.0.join(&manifest_only).is_dir(),
            "ambiguous prefix removed the manifest dir"
        );
    }

    #[test]
    fn cache_delete_reports_nothing_to_delete() {
        let dir = TempCacheDir::new("delete_missing");
        let missing = "8".repeat(64);
        let present = "3".repeat(64);
        write_manifest(&dir.0, &present, "g\n", "heuristic");
        std::fs::write(dir.0.join(format!("{}.wasm", present)), b"\0asm\x01\0\0\0").unwrap();

        // An unknown canonical id resolves (full-id short-circuit) but has no
        // artifacts; the call must stay Ok for idempotency.
        assert!(!delete_entry(&missing, &dir.0).unwrap());
        assert!(cache_delete(&missing, &dir.0).is_ok());
        assert!(
            cache_delete(&missing[..16], &dir.0).is_err(),
            "prefix must miss"
        );

        assert!(delete_entry(&present, &dir.0).unwrap());
        assert!(!dir.0.join(&present).exists());
        assert!(!dir.0.join(format!("{}.wasm", present)).exists());
    }

    #[test]
    fn delete_entry_keeps_artifacts_when_wasm_removal_fails() {
        let dir = TempCacheDir::new("delete_partial_failure");
        let id = "7".repeat(64);
        // A *directory* named `{id}.wasm` makes `remove_file` fail without
        // NotFound on every platform (PermissionDenied on Windows, IsADirectory
        // on Unix), so the `.wasm`-first order is observable.
        std::fs::create_dir_all(dir.0.join(format!("{}.wasm", id))).unwrap();
        write_manifest(&dir.0, &id, "g\n", "heuristic");

        assert!(
            delete_entry(&id, &dir.0).is_err(),
            "expected a removal error"
        );
        assert!(
            dir.0.join(&id).is_dir(),
            "artifact dir was removed despite the .wasm failure"
        );
    }

    #[test]
    fn listable_layout_ids_excludes_partial_dirs_that_delete_can_resolve() {
        let dir = TempCacheDir::new("listable_scope");
        let listed = "4".repeat(64);
        let partial = "6".repeat(64);
        std::fs::write(dir.0.join(format!("{}.wasm", listed)), b"\0asm\x01\0\0\0").unwrap();
        // Canonical-name dir with only `source.rs`: resolvable by prefix so it
        // can be deleted, but not listable (no manifest, no module).
        let partial_dir = dir.0.join(&partial);
        std::fs::create_dir_all(&partial_dir).unwrap();
        std::fs::write(partial_dir.join("source.rs"), "pub fn extract() {}").unwrap();

        let ids = listable_layout_ids(&dir.0);
        assert!(ids.contains(&listed), "wasm layout should be listable");
        assert!(
            !ids.contains(&partial),
            "partially-written artifact dir must not be listable"
        );
        assert!(
            ids.windows(2).all(|w| w[0] <= w[1]),
            "listable ids must be sorted: {ids:?}"
        );
        assert_eq!(resolve_layout_id(&partial[..16], &dir.0).unwrap(), partial);
    }

    #[test]
    fn cache_delete_rejects_traversal() {
        // Assert on the gate directly, never by driving `cache_delete`: if the
        // gate regressed to returning its input, `cache.join("..")` is the temp
        // root and `remove_dir_all` would wipe it, yet the test would still see
        // an Err from the partially failed removal and pass.
        let dir = TempCacheDir::new("delete_traversal");
        assert!(resolve_layout_id("../../etc/passwd", &dir.0).is_err());
        assert!(resolve_layout_id("..", &dir.0).is_err());
    }

    #[test]
    fn is_pdf_path_is_case_insensitive() {
        assert!(is_pdf_path(Path::new("scan.pdf")));
        assert!(is_pdf_path(Path::new("scan.PDF")));
        assert!(is_pdf_path(Path::new("scan.Pdf")));
        assert!(!is_pdf_path(Path::new("scan.pdfx")));
        assert!(!is_pdf_path(Path::new("notes.txt")));
        assert!(!is_pdf_path(Path::new("noext")));
    }

    #[test]
    fn batch_extract_empty_dir_fails_after_writing() {
        // An empty batch writes a valid empty Arrow file but must report
        // failure (non-zero exit for scripts), not silent success.
        let dir = TempCacheDir::new("batch_empty");
        let input = dir.0.join("input");
        std::fs::create_dir_all(&input).unwrap();
        let output = dir.0.join("out.arrow");
        let err = batch_extract(&input, &output, &dir.0.join("cache"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no PDFs extracted successfully"),
            "unexpected error: {err}"
        );
        assert!(output.is_file(), "empty Arrow file should still be written");
    }

    #[test]
    fn batch_extract_rejects_missing_output_parent_before_processing() {
        let dir = TempCacheDir::new("batch_bad_output");
        let input = dir.0.join("input");
        std::fs::create_dir_all(&input).unwrap();
        let output = dir.0.join("no-such-dir").join("out.arrow");
        let err = batch_extract(&input, &output, &dir.0.join("cache"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("output directory does not exist"),
            "unexpected error: {err}"
        );
    }
}
