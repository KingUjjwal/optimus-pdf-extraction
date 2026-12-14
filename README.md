# Optimus

See the [project goal](docs/project-goal.md) for the intended onboarding and batch extraction workflow, and the [performance plan](docs/first-principles-performance-plan.md) for release gates and benchmarks.

**High-Throughput Spatial Layout Analyzer & Agentic Guest Compiler Loop**

Optimus combines **O(N log N) sweep spatial graphs**, **invariant layout fingerprinting (BLAKE3)**, **LLM + heuristic schema inference**, **agentic JIT guest code compilation (Rust → WASM)**, and a parity-verified **Tier-1 declarative plan** fast path for fast, sandboxed, accurate document extraction.

Desktop app powered by **GPUI Kit** (native Rust, GPU-accelerated). CLI for batch/automation. ~263 tests, 8 Rust crates, 60+ Make targets.

> **Toolchain:** Rust ≥ 1.97 (workspace `rust-version`, inherited by every member; wasmtime 50 sets the floor), `wasm32-unknown-unknown` target. `rust-toolchain.toml` tracks stable.

---

## Architecture

```
┌───────────────────────────────────────────────────────────────────────┐
│                         OPTIMUS PIPELINE                               │
│                                                                       │
│  PDF ──► [Core] ──► [Router] ──► [Agent] ──► [Runtime] ──► Arrow     │
│            │            │            │            │                    │
│            ▼            ▼            ▼            ▼                    │
│         Spans        Layout ID    Schema +     Sandboxed               │
│         R-Tree       (BLAKE3)     WASM code    Extraction              │
│         Grid         FS cache     LLM Loop      (wasmtime)             │
│                                                                       │
│  ┌─────────────┐                                               │
│  │ Native UI:  │  GPUI Kit (Rust, GPU-accelerated)              │
│  │  - Open PDF │  In-process pipeline, no IPC bridge            │
│  │  - Schema   │  Editable schema, provider/model status        │
│  │  - Compile  │  Activity log + extraction results             │
│  │  - Extract  │  Scalar fields + transaction rows              │
│  └─────────────┘                                               │
└───────────────────────────────────────────────────────────────────────┘
```

### Crate Breakdown

| Crate | Purpose | Key Capabilities |
|-------|---------|-----------------|
| `optimus-core` | Ingestion & Spatial Mapping | Path-based pdf_oxide extraction (no mmap), sorted-sweep spatial graph with outlier bands, sparse ASCII/Markdown grid, single-pass quality/classification |
| `optimus-router` | Layout Fingerprinting & Routing | Anchor detection (colon/heuristic/regex), BLAKE3 invariant hashing, lock-free filesystem layout cache (`{cache_dir}/{layout_id}.wasm`), cache health validation/repair |
| `optimus-agent` | Agentic Compiler Loop | LLM + heuristic schema inference, dynamic guest Rust code generation, self-correcting compile LLM feedback loop, cost tracking, token budgets |
| `optimus-runtime` | High-Throughput Execution | Wasmtime sandbox (Cranelift), zero-copy FFI, pre-compilation module cache, Rayon parallel pipeline, Arrow RecordBatch output |
| `optimus-guest` | Guest Stdlib | `parse_flat_graph`, `find_right_of`, `find_label_value`, `find_transaction_rows`, `cell_for_header`, `row_to_object`, `emit_json`/`emit_json_typed`, `alloc`/`free_buf` — all `no_std` compatible (15+ fns) |
| `optimus-cli` | CLI Interface | 8 subcommands (extract, batch, cache, grid, ingest, status, benchmark, watch), `--format json|arrow` |
| `optimus-eval` | Deterministic Quality Eval | Field F1 and key-value precision/recall scoring against labeled fixtures |
| `optimus-gpui` | Native Desktop App | GPUI Kit UI, in-process ingest/schema/compile/extract, batch runs, CSV export, span-map preview, recent files, LLM/cache settings, rfd file picker |
| `legacy/src-tauri/` + `legacy/src/` | Retired Tauri/SolidJS shell | Kept for reference only; excluded from the workspace and the default build |

---

## Features

### Spatial Ingestion
- Path-based `pdf_oxide` extraction (no mmap); `extract_spans_from_bytes` also accepts raw bytes
- `pdf_oxide 0.3` span extraction with font metadata (`font_size`, `is_bold`, `is_italic`) + `#[cfg(test)]` mock fallback
- Text-quality gating: U+FFFD / dollar-as-space / substitution-cipher garble / CID-C1 detectors with per-page OCR reasons (`text_quality.rs`)
- PDF type classification: text / scanned / image / mixed via lopdf content-stream sampling, with span-based fallback (`classify.rs`)
- Multi-page stacking in one y-up space: pages are placed downward by their MediaBox height + 50px, so descending y is reading order and sparse pages never overlap the next
- O(N log N) spatial graph via sorted axis sweeps plus wide/tall outlier bands (no R-Tree)
- Cardinal neighbor detection (top/bottom/left/right) with direction-band filtering and non-finite coordinate safety
- ASCII + Markdown grid generation with configurable bucket sizes + `--font-stats--` footer + `compact_grid` token savings

### Layout Fingerprinting
- Anchor detection: colon-suffixed labels, all-uppercase, regex patterns, keyword matches
- Translation-invariant BLAKE3 hashing of top-5 anchor distance vectors
- Lock-free filesystem cache: atomic `{layout_id}.wasm` writes (`tempfile` → `persist`)
- `LayoutHealth` validation: detects missing WASM/manifest/source artifacts
- `repair_layout()` prunes corrupt/incomplete artifacts (no sled restore fallback)

### Schema Inference
- **Heuristic**: `discover_schema_from_spans(spans)` — finds `Label:` spans → nearest right-neighbor value → infers type (`date`/`number`/`string`), plus deterministic key-value detection (`table_kv.rs`), a font-aware prose filter, and a `transactions` **array** field (with detected columns) when `detect_transactions_columns` recognizes a repeated table. Bare `infer_schema(spans)` is the same without the array augmentation.
- **LLM**: `discover_schema_llm(grid, provider, custom_prompt)` — sends compacted ASCII grid to OpenAI/DeepSeek/Anthropic → JSON schema. Supports scalar (`{"field":"type"}`) and array (`{"field":{"type":"array","columns":{"Header":"key"}}}`) fields; an optional custom prompt is treated as authoritative.
- **Codegen priors**: deterministic `key_value_pairs` + `transaction_columns` hints injected into the LLM codegen prompt
- **Manual**: JSON editor with validation in Schema tab

### WASM Compilation
- LLM generates custom Rust guest code (flat scalars, nested objects, typed column arrays) from schema + spatial graph
- Direct `rustc --target wasm32-unknown-unknown` fast path against a cached guest rlib, with `cargo build` fallback
- Self-correcting loop: rustc errors → LLM fix prompt → retry (exponential backoff, max 5 attempts)
- Extraction validation loop: runs WASM, checks all schema fields present and non-empty, runs counterfactual value mutations to reject hardcoded literals, LLM fix if needed (max 3 attempts)
- Tier-1 declarative `ExtractionPlan` fast path: for supported schemas it is persisted only after exact JSON parity against WASM on the sample and mutated graph, bound to `wasm_blake3`; unsupported schemas stay on Rust→WASM
- Artifact caching: `{cache_dir}/{layout_id}.wasm` plus `{cache_dir}/{layout_id}/` with `source.rs`, `manifest.json`, optional `plan.json`, `compile_attempts.json`, and coexist schema variants under `variants/`; same-layout compiles use cross-process locking and preserve the published artifact while a replacement builds
- `TempArtifactGuard`: auto-cleanup on panic/error
- Cache versioning (`CACHE_VERSION=9`): stale entries flagged; the manifest carries `wasm_blake3` so a cached module is only reused when it matches the bytes it was compiled from; v8+ uses the compact `OPTG` binary graph payload with text fallback (v9 adds normalized header matching + full schema column keys in table rows)

### High-Throughput Extraction
- Wasmtime JIT execution (Cranelift `OptLevel::Speed`) with pooling allocator and pre-instantiated module cache
- Stat-based memory fast path (`wasm_len`/`mtime`, manifest, plan) avoiding repeated hashing on warm hits
- Zero-copy FFI: alloc→write→extract→free_buf
- Rayon-parallel pipeline (`process_pdfs_parallel`, `process_pdfs_streaming`)
- Dynamic `ExtractedRecord` via `HashMap<String, serde_json::Value>`
- Typed Apache Arrow RecordBatch output (`build_typed_arrow_record_batch` infers Float64/Boolean/Utf8; `arrow-array` + `arrow-schema`)

### Native Desktop App (GPUI Kit)
- Native, GPU-accelerated Rust UI — no webview, no IPC bridge
- **Open PDF** via native file dialog (`rfd`) → spans, classification, quality, graph, grid, layout ID, cache state
- **Infer Schema** via LLM with deterministic heuristic fallback; editable schema textarea
- **Compile** the LLM/template extraction module and **Extract** in-process with Wasmtime
- Activity log, provider/model status, PDF type, OCR/quality warnings
- Results pane for scalar fields, `_confidence` levels, and transaction/line-item rows
- **Batch PDFs** multi-file pipeline with bounded parallel warm preparation, per-file success, layout, field count, cached status, code/compiler inspector, and CSV export
- **Layout preview** paints span boxes on a GPU canvas per page with page selection and click-to-inspect bounds
- **Code & Compiler tab** virtualized syntax-highlighted Rust viewer, attempt history, and compiler output drawer
- **Recent files** persist to `{cache_dir}/recent.json` and reopen with one click
- **Settings** screen for API key/base URL/model/token budget, saved to `{cache_dir}/config.json`
- Cache directory under the OS data dir; `optimus.toml` and env overrides still apply
- `optimus <file.pdf>` opens a document directly; `optimus --self-test <pdf>` runs the pipeline headlessly
- Legacy Tauri/SolidJS shell is retired (`legacy/src-tauri/`, `legacy/src/`) and excluded from the workspace

---

## Quick Start

### Prerequisites
```bash
rustup target add wasm32-unknown-unknown
```

### Development
```bash
make dev                # Native GPUI desktop app (cargo run -p optimus-gpui)
make build              # Build entire workspace (debug)
make check              # Cargo check (includes the native app)
make test               # All tests (~263)
make test-all           # Full CI gate: lint + tests
```

The retired Tauri/SolidJS shell is archived under `legacy/src-tauri/` and
`legacy/src/`, excluded from the workspace and no longer part of the release
build. `make dev-tauri` / `make dev-frontend` now only print an archive notice.

### CLI
```bash
make cli-extract PDF=path/to/file.pdf
make cli-batch INPUT=dir/ OUTPUT=out.arrow
make cli-ingest INPUT=dir/
make cli-status
make cli-benchmark COUNT=1000
make cli-grid PDF=path/to/file.pdf
make cli-watch DIR=dir/
make cli-cache-list
make cli-cache-clear
```

### Build & Release
```bash
make build-release      # Optimized build
make release            # Lint → test → build --release
make package            # Versioned ZIP/tarball in dist/ (portable build)
make bundle             # Full release gate plus dist/ archive
```

### Lint & Format
```bash
make lint               # clippy + fmt check (frontend archived)
make fmt                # Auto-format Rust code
make clippy             # Clippy warnings-as-errors
```

### Clean
```bash
make clean              # Clean target/ + cache
make clean-all          # Nuclear: everything
make clean-cache        # Layout cache only
```

### Benchmark
```bash
make bench              # Criterion benchmarks
make bench-all          # Criterion + CLI benchmark (5000 iterations)
```

### Knowledge Graph (graphify)
```bash
make graphify           # Full extraction + clustering
make graphify-incremental  # Changed files only
make graphify-full      # Clear cache + full rebuild
```

### Stats
```bash
make stats              # LOC, crate versions, cache size
make size               # Binary sizes
make outdated           # Check for outdated deps
```

---

## Pipeline Flow

```
1. Upload PDF
   └─ extract_spans → TextSpan[] (x0,y0,x1,y1,text)

2. Build Spatial Graph
   └─ Sorted sweep neighbor queries (with outlier bands) → SpatialGraph { nodes: SpatialNode[] }
   └─ Each node: nearest_top, nearest_bottom, nearest_left, nearest_right

3. Layout Fingerprint
   └─ Anchor detection (ends with :, uppercase, keywords)
   └─ Distance vectors (dx,dy) between top 5 anchors
   └─ BLAKE3 hash → layout_id

4. Cache Lookup
   ├─ Cached → read {layout_id}.wasm → jump to step 6
   └─ Miss   → continue to step 5

5. Compilation (cache miss only)
   ├─ Schema inference (heuristic or LLM)
   ├─ Generate guest Rust code (template or LLM)
   ├─ cargo build --target wasm32-unknown-unknown
   ├─ [if fail] LLM fix → retry (exponential backoff, max 5)
   ├─ WASM validation (wasmtime test run)
   ├─ [if fail] LLM fix → recompile (max 3)
   └─ Persist: {layout_id}.wasm + manifest.json

6. Extraction
   ├─ WasmHost::execute_extraction(layout_id, wasm_bytes, flat_graph)
   ├─ Guest: parse_flat_graph → find_right_of(labels) → emit_json
   └─ Host: read JSON → ExtractedRecord → Arrow RecordBatch

7. Output
   └─ Copy JSON / Copy CSV / Arrow IPC export
```

---

## Configuration

All configurable via `optimus.toml` or environment variables:

```toml
[core]
max_spans = 100000
grid_x_bucket = 8
grid_y_bucket = 15

[llm]
# Provider auto-detected from base_url
base_url = "https://api.openai.com/v1"     # OPTIMUS_LLM_BASE_URL
model = "gpt-4o-mini"                       # OPTIMUS_LLM_MODEL
# API key via env: OPTIMUS_LLM_API_KEY
max_tokens_per_call = 16384   # reasoning models need headroom for codegen
input_cost_per_1m = 0.15
output_cost_per_1m = 0.60

[compilation]
max_compile_retries = 5                     # OPTIMUS_MAX_COMPILE_RETRIES
max_extraction_retries = 3                  # OPTIMUS_MAX_EXTRACTION_RETRIES
max_cost_per_layout_cents = 50              # OPTIMUS_MAX_COST_PER_LAYOUT

[runtime]
parallel_docs = 0                           # 0 = CPU count
batch_size = 1024
precompile_on_startup = true

[cache]
dir = "./optimus_cache"
```

**OpenCode Go:** use `OPTIMUS_LLM_BASE_URL=https://opencode.ai/inference/go/openai/v1`.
Clients must send a stable `x-opencode-session` header; Optimus derives one
automatically for `opencode.ai` URLs and accepts an explicit
`OPTIMUS_LLM_SESSION_ID` override. Pay-as-you-go and free Zen endpoints reject Go
keys (`402`/`429`).

**Live LLM test:** the schema → codegen → compile → extract loop is covered by
ignored tests (network + key required):

```sh
OPTIMUS_LLM_API_KEY=... OPTIMUS_LLM_BASE_URL=... OPTIMUS_LLM_MODEL=... \
  cargo test -p optimus-runtime --test llm_live -- --ignored --nocapture
```

---

## Test Suite

~263 tests across the workspace (unit + integration), plus 3 `proptest`
property tests in `optimus-core` and libFuzzer targets under `fuzz/`.

| Suite | Location |
|-------|----------|
| Unit (core/router/agent/runtime/guest/eval) | each crate's `src/` `#[cfg(test)]` modules |
| Property (core) | `optimus-core/src/{lib,classify,text_quality}.rs` (`proptest`) |
| Integration (core/router/runtime) | each crate's `tests/` |
| JIT end-to-end | `optimus-runtime/tests/integration_test.rs` (compiles + runs real WASM) |
| Native UI | `optimus-gpui/src/lib.rs` and `src/pipeline.rs` (tokenizer/CSV/schema helpers; pipeline + cache-entry tests) |
| Live LLM loop (ignored) | `optimus-runtime/tests/llm_live.rs` (schema + codegen + extraction; needs a key) |
| Fuzzing (nightly) | `fuzz/fuzz_targets/` — `make fuzz` |

---

## Stack

| Layer | Technology |
|-------|-----------|
| Desktop framework | GPUI Kit 0.10 (GPUI + gpui-component) |
| Native file dialog | `rfd` |
| PDF ingestion | `pdf_oxide` (path-based extraction, no mmap) |
| Spatial indexing | sorted sweeps + outlier bands (no R-Tree) |
| Hashing | BLAKE3 |
| Layout cache | Filesystem (`{cache_dir}/{layout_id}.wasm`, atomic writes) |
| LLM | OpenAI-compatible / Anthropic (via reqwest) |
| Compilation | `rustc --target wasm32-unknown-unknown` |
| WASM runtime | `wasmtime` (Cranelift) |
| Parallelism | Rayon + tokio |
| Output | Apache Arrow IPC (`arrow-array` / `arrow-schema` / `arrow-ipc`) |
| CLI | clap |
| Observability | tracing + tracing-subscriber |
| Config | TOML + env vars |
| Testing | Rust native + criterion (benchmarks) |

---

## File Map

```
Optimus/
├── docs/first-principles-performance-plan.md  # Release plan + measurements
├── README.md                  # This file
├── Makefile                   # 60+ build/dev/test targets
├── optimus.toml               # Runtime configuration
├── Cargo.toml                 # Workspace root (native GPUI app)
├── optimus-gpui/              # Native desktop app (GPUI Kit, binary `optimus`)
│   └── src/main.rs            # In-process ingest/schema/compile/extract UI
├── legacy/src-tauri/ + legacy/src/  # Retired Tauri/SolidJS shell (not in workspace)
│
├── optimus-core/              # Crate: Ingestion & Spatial Mapping
│   ├── src/lib.rs             # TextSpan, SpatialGraph, GridConfig, ExtractionError
│   └── tests/integration_test.rs
│
├── optimus-router/            # Crate: Layout Fingerprinting
│   ├── src/lib.rs             # LayoutDb, AnchorDetector, calculate_layout_id
│   └── tests/
│
├── optimus-agent/             # Crate: LLM & JIT Compiler
│   ├── src/lib.rs             # Re-exports
│   ├── src/schema.rs          # infer_schema, discover_schema (heuristic + LLM)
│   ├── src/codegen.rs         # build_code_template, generate_guest_rust_code
│   ├── src/compiler.rs        # compile_extraction_logic, TempArtifactGuard
│   ├── src/llm.rs             # LlmProvider, ChatProvider, AnthropicProvider
│   ├── src/config.rs          # LlmConfig, CompilationConfig, CostTracker
│   └── src/templates.rs       # 4 LLM prompt templates
│
├── optimus-runtime/           # Crate: Execution Engine
│   ├── src/lib.rs             # WasmHost, ProcessSummary, Arrow builders
│   └── tests/
│
├── optimus-guest/             # Crate: WASM Guest Stdlib
│   └── src/lib.rs             # parse_flat_graph, find_right_of, emit_json
│
├── optimus-cli/               # Crate: CLI
│   ├── src/main.rs            # 8 subcommands (clap)
│   └── src/commands.rs        # extract, batch, cache, grid, ingest, etc.
│
├── legacy/src-tauri/ + legacy/src/  # Retired Tauri/SolidJS shell (reference only)
│                              # Excluded from the workspace; targets print an archive notice
│

└── graphify-out/              # Knowledge graph outputs
    ├── graph.json             # Node + edge data
    ├── graph.html             # Interactive visualization
    └── GRAPH_REPORT.md        # Audit report
```

---

*Optimus — spatial document intelligence compiled on the fly at WebAssembly speeds.*
