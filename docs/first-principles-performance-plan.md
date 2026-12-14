# Optimus performance and release plan

[Project goal](project-goal.md) defines the workflow and release evidence. Optimize the high-volume cache-hit path first. Measure cold onboarding independently because provider latency and compilation have different costs and failure modes.

## Provisional targets

| Workflow | Measurement boundary | Initial target |
|---|---|---:|
| Open a typical text PDF | File open through first usable document view | p95 ≤25 ms |
| Warm extraction | Prepared spans through a typed result, including routing and cache verification | p95 ≤0.5 ms |
| Batch throughput | Mixed provider layouts, including PDF ingest and output writes | Establish documents/s and peak RSS on 100 and 1,000 files |
| GPUI rendering | UI-thread work on populated views while scrolling | p95 ≤4 ms |
| Declarative build, if adopted | Validated schema through a ready-to-execute plan after discovery | p95 ≤5 ms |
| Rust/WASM onboarding | Separate schema response, code generation, compilation, validation, and retries | Establish p50/p95 and costs before setting a target |

Report corpus composition, pages and spans per document, hardware, profile, worker count, file-cache condition, and whether the WASM engine is already warm. Track p50, p95, p99, peak process RSS, batch throughput, and exact-value accuracy. Start with small fixtures for repeatability, then add long and variable documents. The targets are hypotheses until representative workloads are measured.

## Measured verification (final edit)

Environment: Windows, AMD Ryzen 7 4800H (8 cores / 16 logical threads), rustc 1.98.1, `--release` build, fixtures in `optimus-core/tests/fixtures/` (form 8 spans, invoice 21, report 7, statement 27; two-page continuation statement; changed-value holdouts for invoice and statement). Commands: `cargo run --release -p optimus-eval -- --extract` and the two Criterion benches below. Detector field F1 / key-value precision / recall are **1.000** on form, invoice, report, and statement. Golden seed and holdout values all match exactly; every fixture publishes a parity-verified Tier-1 plan, and both holdouts reuse the seed layout cache with changed values (`cached=true, tier-1=plan`).

| Fixture | Spans | Tier-1 path | Ingest ms | Cold offline extraction ms | Warm p50 ms | Warm p95 ms | Warm p99 ms |
|---|---:|---|---:|---:|---:|---:|---:|
| Form | 8 | plan | 0.820 | 535.091 | 0.112 | 0.139 | 0.166 |
| Invoice | 21 | plan | 0.872 | 460.182 | 0.132 | 0.175 | 0.200 |
| Report | 7 | plan | 0.783 | 444.626 | 0.107 | 0.134 | 0.244 |
| Statement (2 pages) | 27 | plan | 0.957 | 381.576 | 0.133 | 0.157 | 0.238 |

Cold includes local direct-rustc WASM compilation and validation; times include first-run `rustc`/rlib cache state and vary per run. Warm starts from extracted spans and includes graph construction, cache signature verification, verified-plan evaluation, and typed output decode (100 samples per fixture, single-threaded, Wasmtime host warm). Holdout extraction reuses the cached extractor in ~0.28 ms (invoice 0.285 ms, statement 0.202 ms). All four fixtures are now under the 0.5 ms warm p95 target. Peak RSS and large-corpus (100/1,000 file) batch throughput and GPUI frame latency were not measured in this pass and remain open measurements.

Criterion (`cargo bench -p optimus-core --bench pipeline_e2e`, bench profile, single process; timings are 95% CI upper bounds shown for the median estimate):
- `invoice_extract_classify_quality`: ~721 µs (705–742 µs)
- `invoice_graph_and_grid`: ~7.22 µs (7.14–7.32 µs)
- `100p_text_quality_and_font_stats` (synthetic 100-page, 40 rows/page): ~1.14 ms (1.05–1.25 ms)
- `100p_grid_with_font_stats` (same synthetic 100-page doc): ~2.52 ms (2.50–2.55 ms)
- `20p_build_spatial_graph` (synthetic 20-page, 40 rows/page): ~8.11 ms (7.95–8.22 ms)

Criterion (`cargo bench -p optimus-runtime --bench runtime_e2e`, bench profile, single process; OS file cache warm, invoice fixture): `tier1_plan_evaluate_and_parse` ~7.45 µs (7.23–7.64 µs); `tier1_plan_compile` ~8.55 µs (8.42–8.71 µs); `warm_extract_from_spans_binary_plan` ~111 µs (110.3–111.8 µs, includes span→graph and cache signature checks); `warm_wasm_execute_and_parse` ~490 µs (484–498 µs); `serialize_flat_graph_and_execute` ~495 µs (490–502 µs); `parallel_batch_16_cached_pdfs` ~3.29 ms for 16 files = ~4,866 documents/s (full PDF ingest + warm extraction across the Rayon pool, shared precompiled host, warm plan cache). This is a 4.4× speedup for plan evaluation over WASM execution at the prepared-graph boundary and ~4.4× on the full warm extraction path.

## Implemented so far

- `optimus-eval --extract` runs the production offline extractor on independently labeled seed values and changed-value holdouts, verifies cold and warm results match raw WASM and the persisted Tier-1 plan, fails on any mismatch, and reports ingest, cold extraction, and 100-sample warm latency per fixture. The detector score remains a separate measure. Dotted fixture names resolve correctly, and malformed scored fixtures surface as errors.
- Explicit schemas are checked against cached contracts (`schemas_match`). Schema-keyed variant artifacts coexist under `{layout_id}/variants/{schema_hash}.{wasm,manifest.json,plan.json}`. Recompilation preserves the published extractor until validation succeeds and keeps the successful WASM module into validation. A failed compile after an extraction repair returns to the compilation repair prompt.
- Compilation validates exact output shape, non-empty fields, and counterfactual-mutated values (rejecting hardcoded literals). Direct `rustc` compilation against a cached guest rlib is used with a safe `cargo build` fallback. Same-layout compiles are serialized by a cross-process advisory lock plus an in-process async lock; `compile_extraction_logic_if_missing` rechecks the published artifact after acquiring the lock.
- The runtime verifies manifest and executable bytes together, reuses Wasmtime pooling + `InstancePre`, caches memory entries with a stat-based disk signature (wasm, manifest, plan), and uses the compact `OPTG` binary graph ABI (v8+, current v9) with text fallback. Compilation validation and runtime execution both enforce a per-memory limit and fuel budget. Full-record parsing goes directly into the output map.
- Tier-1 declarative `ExtractionPlan` (`optimus-agent/src/ir.rs`) compiles supported schemas (flat scalars, nested objects, column arrays) in microseconds. A plan is persisted only after exact JSON parity against WASM output on the onboarding sample **and** the counterfactual-mutated graph, bound to the exact `.wasm` bytes via `wasm_blake3`, and re-verified on load (version + schema fingerprint + bytes). Unsupported or mismatching schemas fall back to WASM. Runtime, CLI eval, and GPUI use this verified fast path; Tier-2 Rust→WASM remains first-class.
- GPUI batches prepare warm files in bounded parallel chunks and prepare an ASCII grid only for onboarding. Cold files are onboarded in input order with a cache recheck. Oversize documents report the configured span limit explicitly. CLI watch reuses its Wasmtime host, debounces create events, tracks per-file revisions, and bounds its session map.
- Ingestion avoids a tempfile, classifies and extracts spans in one pass when clean, and the spatial graph uses sorted sweeps plus outlier lists (no R-Tree). Codegen supports nested object fields, typed arrays, and uses single-pass guest lookups. The GPUI Code tab virtualizes lines and the span preview paints on a canvas. Provider instances share an HTTP connection pool; LLM history writes are buffered on a background thread.
- CLI diagnostics expose cache status including Tier-1 plan status; `cache inspect` prints `plan.json`, `manifest.json`, and `source.rs`. `optimus --self-test <pdf>` runs a headless ingest→schema→compile→extract check for the desktop app.

## Release blockers and work order

Status after this pass: the items summarized under "Implemented so far" are done, including the Tier-1 plan gate, schema variants, single-flight compile locking, measured warm/batch paths, and end-to-end CLI/desktop smoke checks. The remaining open roadmap work below includes explicit operator approval/artifact revisions, OCR accuracy evaluation, adversarial routing on a broader provider corpus, procedural-rich schema contract validation, large-corpus RSS/streaming bounds, and GPUI frame-time profiling.

### 1. Prove generalization and make approval explicit

- Extend the seed and holdout corpus to cover repeated labels, empty and sparse table cells, page continuation, nested arrays and objects, variable row counts, date and currency types, selected regions, changed layouts, and OCR-required documents. Use synthetic or approved samples. The current corpus labels ten seed values and four invoice holdout values.
- Define a recursive schema contract, required and optional values, normalized types, and whether exact formatting is preserved. Validate that contract throughout discovery, compilation, execution, and export. Track table cell accuracy and exact-record accuracy alongside field F1. Keep detector F1/KV at its established 1.000 on the three scoring fixtures.
- Expand scripted-provider tests beyond the compile–extract–repair path. Evaluate representative real models separately. Validate hardcoding against changed-value holdouts. Consider synthetic mutations only where a value can be isolated without invalidating layout or introducing ambiguous expected results.
- Add explicit approval and artifact revisions. Distinguish cached candidate artifacts from approved extractors. Offer a headless workflow equivalent to schema approval and inspectable diagnostics. Define what a batch does on an unknown or ambiguous layout and how operators approve onboarding. Preserve local inference and batch execution when a provider is unavailable.
- Define how the UI and headless paths report scanned, mixed, corrupt, and partially decoded documents. Gate unreliable output before onboarding or production extraction. Evaluate OCR accuracy and cost as a separate stage.

### 2. Make routing and publishing reliable under daily load

- Verify layout matching with adversarial examples from normal business documents, including different providers with identical anchor geometry and dynamic values that look like anchors. Combine label identity and tolerant geometry with an explicit ambiguity decision. Plan migration of existing layout IDs and preserve a content-specific fallback for sparse anchors.
- Make metadata, executable, generated source, and compile diagnostics one revision. Stage new revisions, verify hashes, and advance the approved revision with one atomic update. The current two-file format detects a torn publish. A crash between replacements can still cause a temporary cache miss. Split heavy preview data from fast-path metadata once the revision format is defined.
- Add cross-process single-flight for automatic onboarding keyed by cache root, layout, and contract. Check the published artifact after acquiring the lock. Explicit rebuilds must still work. Use isolated scratch paths and exercise cancellation, interrupted publication, same-layout batches, and unrelated layouts compiling concurrently.
- Bound watch queues and retry transient copy failures. Track file revisions so files rewritten at an existing path can be processed again. Report per-file failures independently and preserve deterministic export ordering where callers depend on it.
- Bound compiler subprocess resources and filesystem access. Runtime WASM isolation applies once compilation has completed.

### 3. Profile stages and remove measured overhead

- Profile PDF parse, classification, text quality, fingerprinting, graph construction, prompt grid generation, manifest validation, WASM preparation and execution, output serialization, and GUI rendering. Add large fixture and batch cases before using microbenchmarks to choose architecture changes.
- Reuse an opened PDF or existing text spans for classification where results remain equivalent. Preserve scanned and mixed-page detection. Compare single-pass quality and font statistics, bounded anchor selection without changing existing hashes, page-aware neighbor search, and sparse prompt-grid rendering against measured baselines.
- Profile artifact reads and instance setup after pre-instantiation reuse. Evaluate revision-aware memory cache entries with verified hashes, pooling, and a versioned binary graph ABI only where the measurements justify them. Preserve safe parsing, compatibility checks, and correctness for variable rows.
- Measure GPUI before memoizing tokenization and schema counts, virtualizing large results, or moving the span map to a canvas. Keep worker-to-UI updates bounded and leave document changes responsive.
- Design typed, streaming export after the schema contract is defined. Preserve source-file attribution, array order, and explicit nulls. Test mixed-layout exports across chunk boundaries and bound memory as corpus size grows.

### 4. Evaluate declarative extraction as an optimization

Prototype a versioned extraction plan for common label and table rules. Benchmark plan construction and execution against the WASM path using the same held-out outputs. Gate its use on exact parity, useful diagnostics, and an explicit capability decision. Keep Rust→WASM for procedural extraction. Compare direct Rust compilation against Cargo only after measuring build time and accounting for toolchain compatibility and isolation.

## Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -j 1
cargo run --release -p optimus-eval -- --extract
cargo bench -p optimus-core --bench pipeline_e2e
cargo bench -p optimus-runtime --bench runtime_e2e
# Headless desktop pipeline on every fixture (also launched the real GPUI app):
cargo run -p optimus-gpui -- --self-test optimus-core/tests/fixtures/invoice.pdf
cargo run -p optimus-cli -- extract optimus-core/tests/fixtures/invoice.pdf --cache <tmp>
cargo run -p optimus-cli -- batch --input <dir-of-fixtures> --output <tmp>.arrow --cache <tmp>
cargo run -p optimus-cli -- status --cache <tmp>
cargo run -p optimus-cli -- cache inspect <id-prefix> --cache <tmp>
cargo run -p optimus-cli -- benchmark --count 200 --cache <tmp>
```

End-to-end UX smoke checks performed after the final edits: CLI `generate-grid`, `extract` JSON and Arrow, same-layout holdout cache hit, mixed-layout `batch` over 8 PDFs (8/8 success), `status`/`cache list`/`cache inspect` (shows `plan.json` version/schema/wasm binding), `benchmark`, warm `ingest`, `cache delete`/`clear`, corrupt+good batch isolation (1 success/1 reported failure, exit 0), bad-input error, and `watch` picking up a new PDF and a same-layout holdout without recompiling. Desktop UX: `--self-test` passed on all six labeled fixtures (exit 0, expected JSON) and the native GPUI window launched with `invoice.pdf` and stayed alive for the smoke window with no stderr errors.

Use `cargo run -p optimus-eval -- <fixtures-dir>` for detector scoring. A scored PDF has a same-stem `.ground_truth.json` file. The optional `values` object holds exact labeled output values. Use `--extract` to verify those values against cached and uncached execution. Report results with the corpus and build profile.

