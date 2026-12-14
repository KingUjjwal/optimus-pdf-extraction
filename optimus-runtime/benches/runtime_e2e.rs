use criterion::{black_box, criterion_group, criterion_main, Criterion};
use optimus_agent::{compile_extraction_logic, discover_schema_from_spans, serialize_flat_graph};
use optimus_core::{build_spatial_graph, extract_spans};
use optimus_router::calculate_layout_id;
use optimus_runtime::{parse_extracted_with_confidence, process_pdfs_summary, WasmHost};
use std::path::Path;

fn bench_runtime_e2e(c: &mut Criterion) {
    let invoice_path = Path::new("../optimus-core/tests/fixtures/invoice.pdf");
    if !invoice_path.exists() {
        return;
    }

    let spans = extract_spans(invoice_path).expect("extract invoice spans");
    let graph = build_spatial_graph(&spans);
    let flat_graph = serialize_flat_graph(&graph);
    let layout_id = calculate_layout_id(&spans);
    let schema = discover_schema_from_spans(&spans);

    let cache_dir = tempfile::tempdir().expect("tempdir");
    let wasm_bytes = compile_extraction_logic(&layout_id, &graph, &schema, cache_dir.path())
        .expect("compile invoice wasm");
    let plan =
        optimus_agent::load_verified_plan(&layout_id, cache_dir.path(), &schema, &wasm_bytes)
            .expect("tier-1 plan verified for invoice schema");

    let host = WasmHost::new();
    host.precompile(&layout_id, &wasm_bytes)
        .expect("precompile invoice wasm");

    let mut group = c.benchmark_group("runtime_e2e");
    group.sample_size(30);

    group.bench_function("tier1_plan_evaluate_and_parse", |b| {
        b.iter(|| {
            let fields = black_box(&plan).evaluate_spatial(black_box(&graph));
            black_box(fields)
        })
    });

    group.bench_function("tier1_plan_compile", |b| {
        b.iter(|| black_box(optimus_agent::try_compile_plan(black_box(&schema))))
    });

    group.bench_function("warm_extract_from_spans_binary_plan", |b| {
        b.iter(|| {
            let (record, _, _, cached) =
                optimus_runtime::extract_from_spans(&host, black_box(&spans), cache_dir.path())
                    .unwrap();
            assert!(cached);
            black_box(record)
        })
    });

    group.bench_function("warm_wasm_execute_and_parse", |b| {
        b.iter(|| {
            let out = host
                .execute_extraction(
                    black_box(&layout_id),
                    black_box(&wasm_bytes),
                    black_box(&flat_graph),
                )
                .unwrap();
            let parsed = parse_extracted_with_confidence(&out).unwrap();
            black_box(parsed)
        })
    });

    group.bench_function("serialize_flat_graph_and_execute", |b| {
        b.iter(|| {
            let fg = serialize_flat_graph(black_box(&graph));
            let out = host
                .execute_extraction(black_box(&layout_id), black_box(&wasm_bytes), &fg)
                .unwrap();
            let parsed = parse_extracted_with_confidence(&out).unwrap();
            black_box(parsed)
        })
    });

    // Warm batch of 16 cached documents sharing the same layout.
    let batch_dir = tempfile::tempdir().expect("batch dir");
    let pdf_bytes = std::fs::read(invoice_path).expect("read invoice.pdf");
    let mut batch_paths = Vec::with_capacity(16);
    for i in 0..16 {
        let p = batch_dir.path().join(format!("inv_{i}.pdf"));
        std::fs::write(&p, &pdf_bytes).expect("write batch pdf");
        batch_paths.push(p);
    }
    let path_refs: Vec<&Path> = batch_paths.iter().map(|p| p.as_path()).collect();
    // Pre-warm the shared host cache.
    let warm_summary = process_pdfs_summary(&path_refs, cache_dir.path());
    assert_eq!(warm_summary.success, 16);

    group.bench_function("parallel_batch_16_cached_pdfs", |b| {
        b.iter(|| {
            let summary = process_pdfs_summary(black_box(&path_refs), black_box(cache_dir.path()));
            black_box(summary.success)
        })
    });

    group.finish();
}

criterion_group!(benches, bench_runtime_e2e);
criterion_main!(benches);
