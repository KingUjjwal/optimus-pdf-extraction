# Optimus — Agent Guide

## Workspace
Multi-crate Rust workspace + native GPUI Kit desktop app. The retired Tauri v2 + SolidJS shell remains in `legacy/src-tauri/` and `legacy/src/` for reference, but it is **excluded from the workspace** and no longer built or shipped.

| Crate | Purpose |
|-------|---------|
| `optimus-core` | PDF ingestion, spatial graph (R-Tree), ASCII grid + `compact_grid`, text-quality gates (`text_quality.rs`), PDF type classification (`classify.rs`), font-size stats (`font_stats.rs`); mock span fallback under `#[cfg(test)]` |
| `optimus-router` | Layout fingerprinting (BLAKE3 anchor distance vectors), sled cache |
| `optimus-agent` | LLM + heuristic schema inference, deterministic key-value/transaction detection (`table_kv.rs`), layout priors, Rust→WASM codegen, self-correcting compile loop |
| `optimus-guest` | `no_std` WASM guest stdlib: `parse_flat_graph`, `find_right_of`, `find_label_value`, `find_transaction_rows`, `cell_for_header`, `row_to_object`, `emit_json`/`emit_json_typed`, `alloc`/`free_buf` (15+ fns) |
| `optimus-runtime` | Wasmtime host (Cranelift), Rayon parallel pipeline, Arrow RecordBatch output |
| `optimus-cli` | CLI (clap, 8 subcommands) |
| `optimus-gpui` | Native desktop app (`gpui-kit 0.10`), binary `optimus`; calls core/agent/runtime in-process (no IPC). Open → Infer → Compile → Extract, batch multi-PDF runs, CSV export, span-map preview, recent files, schema textarea, settings (LLM + cache browser), activity log, results pane, native `rfd` file picker |
| `legacy/src-tauri/` + `legacy/src/` | **Retired** Tauri/SolidJS shell - reference only, excluded from the workspace (`make dev-tauri` prints an archive notice) |

## Key Commands
```sh
make dev-ui              # cargo run -p optimus-gpui (native desktop app)
make dev-tauri           # legacy notice: Tauri shell archived under legacy/
make lint                # fmt-check + clippy
make test                # cargo test --workspace (needs PDF fixtures in optimus-core/tests/fixtures/)
make test-unit           # cargo test --workspace --lib
make test-integration    # cargo test --workspace --test '*'
make release             # lint → test → build --release
make package             # versioned portable ZIP/tarball in dist/
make bundle              # full release gate plus dist/ archive
make cli-extract PDF=a.pdf  # cargo run --bin optimus-cli -- extract ...
make cli-grid PDF=a.pdf     # ASCII grid dump for debugging
make bench               # criterion benchmarks (3 crates)
make clean-all           # nuclear: rm target/ cache/ dist/ node_modules/.vite graphify-out/
```
The GPUI app (`optimus-gpui/src/main.rs`) replaces the old wizard command surface; it reads `optimus.toml`, env overrides, and `{cache_dir}/config.json`.

## Convention Gotchas

- **Toolchain & deps**: Rust ≥ 1.96 (pinned via `rust-toolchain.toml`; wasmtime 49 MSRV). `wasmtime 49`, `arrow 60`, `reqwest 0.13`, `lopdf 0.45`. `pdf_oxide` is pinned `=0.3.77` (0.3.78 fails to compile upstream). reqwest uses **native-tls** (not the default rustls/aws-lc-rs) — Linux builds need `libssl-dev`/`pkg-config`.
- **`#[tracing::instrument]`** on all public fns. `tracing-subscriber` with env-filter (`RUST_LOG=info`).
- **`extract_spans` mock fallback**: When `pdf_oxide` fails during tests, returns mock spans via `#[cfg(test)]` gate (`optimus-core/src/lib.rs`). Non-test builds return `Err`. Uses `pdf_oxide 0.3` spans, which carry `font_size`/`is_bold`/`is_italic` metadata.
- **`extract_spans_with_quality`**: runs `analyze_text_quality` (U+FFFD, dollar-as-space, substitution-cipher garble, CID/C1 garbage) and returns a `TextQualityReport` with per-page OCR reasons. Ingest emits `has_encoding_issues`/`pages_needing_ocr` on `pipeline:ingest-done`.
- **PDF classification**: `detect_pdf_type` uses lopdf 0.45 content-stream sampling (text/scanned/image/mixed, per-page OCR reasons). Falls back to span-based classification when lopdf can't parse (e.g. ReportLab's `%` comment inside the trailer dict). Ingest emits `pipeline:classify-done`; scanned docs route to OCR (`pipeline:ocr-needed`, `needs_ocr`).
- **Multi-page PDF**: `extract_spans` loops all pages in one y-up space. Page 1 keeps its raw PDF y; every later page is stacked **downward** by its MediaBox height + a 50px `PAGE_STACK_GAP` (negative offsets), so descending y is reading order across the document and sparse pages cannot overlap the next. `TextSpan.page` is 1-indexed. `find_transaction_rows` sorts rows by descending y (top-to-bottom across pages); `rows_below(graph, above_y)` means `y0 < above_y` and also returns top-to-bottom.
- **Guest label lookup**: `find_label_value` prefers a right-hand neighbour, then a below neighbour (form-style `Bill To:` over `Acme Corp`), then an inline `Label: value` span; `find_label_values` batch-resolves labels through the same path.
- **Spatial neighbours**: the R-Tree corridor probes use `locate_in_envelope_intersecting` plus a direction band (vertical overlap for left/right, horizontal for top/bottom) — containment-only queries missed values wider than their labels.
- **Font stats**: `calculate_font_stats`/`compute_heading_tiers`/`font_size_rarity` drive the `--font-stats--` grid footer (enabled via `GridConfig.include_font_size`) and the font-aware prose filter in `infer_schema`.
- **LLM prompts**: `discover_schema_llm` compacts the grid (`compact_grid`) before prompting; codegen receives deterministic **layout priors** (`key_value_pairs` + `transaction_columns`) built in `compiler.rs::build_layout_priors`.
- **`infer_schema` is the LLM fallback** — when LLM fails/times out, use `discover_schema_from_spans(&spans)`, which runs `infer_schema_with_features` (heuristic right-neighbor type detection augmented by `detect_key_value_pairs` in `table_kv.rs`) **and** appends a `transactions` **array** field when `detect_transactions_columns` (`schema.rs`) finds table columns. The native GPUI app, CLI and runtime all use this so repeated tables extract as arrays, not a single object.
- **Schema-discovery prompt supports arrays** — `SCHEMA_DISCOVERY_SYSTEM` documents the `{"field": {"type":"array","columns":{"Header":"key"}}}` form; `discover_schema_llm` accepts a `custom_prompt` (authoritative, prepended to the user message) and `normalize_schema_arrays` converts loose LLM shapes (`{"field":["Date"]}`, `{"field":"array"}`) to that canonical form.
- **GPUI app state** — `optimus-gpui/src/main.rs` keeps ingest/schema/compile/extract in one `OptimusApp` entity. Blocking pipeline work runs via `cx.background_spawn`; a static Tokio runtime drives the async LLM compiler. Store the `Task` handle on the view so closing the window cancels work.
- **`flat_graph` stored in `LayoutManifest`** — the GPUI extract step reads it from `manifest.json`, not from schema.
- **Cache artifacts**: `{cache_dir}/{layout_id}/manifest.json` + `source.rs`; WASM at `{cache_dir}/{layout_id}.wasm`. `CACHE_VERSION=5` in `LayoutManifest` (bumped when the embedded guest stdlib changes).
- **WASM compilation**: `cargo build --target wasm32-unknown-unknown --release` in a temp crate. Requires `rustup target add wasm32-unknown-unknown`. Determinism pinned per-temp-crate via `[profile.release] codegen-units = 1` in the generated `Cargo.toml`.
- **LLM config precedence**: env vars `OPTIMUS_LLM_*` override `optimus.toml`; UI-saved config in `cache_dir/config.json` overrides both. `max_tokens_per_call` defaults to 16384 — reasoning models otherwise return empty `content` after spending a smaller budget on hidden reasoning (the client now rejects empty completions and reports `finish_reason`).
- **OpenCode Go**: base URL `https://opencode.ai/inference/go/openai/v1` requires a stable `x-opencode-session` header. The provider auto-derives one for `opencode.ai` URLs; `OPTIMUS_LLM_SESSION_ID` overrides it. Free/pay-as-you-go Zen endpoints reject Go keys.
- **Live LLM test**: `cargo test -p optimus-runtime --test llm_live -- --ignored --nocapture` exercises schema discovery, codegen, the fix loop and extraction against a real provider (env key; ignored by default).
- **Native UI**: `gpui-kit 0.10` (`use gpui_kit::*` + `gpui_kit::component::*`). Custom `Div` styling helpers such as `font_bold` come from `gpui_kit::base::StyledExt`; import it explicitly. Use `onSettled`/`cx.spawn`/`background_spawn`, not web APIs. The retired SolidJS frontend still needs `bun install`, but is not part of the workspace build.
- **`.cargo/config.toml`**: uses cargo defaults for dev/test profiles (fast incremental builds); WASM determinism is handled at the JIT call site (see WASM compilation).
- **`compile_extraction_logic` is async**; `compile_extraction_logic_sync` wraps it via `OnceLock<tokio::runtime::Runtime>`.
- **`WasmHost` shared via `Arc`** across Rayon threads. Module cache is `Arc<RwLock<HashMap<String, Module>>>`.
- **Retired Tauri commands**: live in `legacy/src-tauri/src/commands/` (not built). If revived, keep `spawn_blocking` for CPU work and path validation (`commands/validation.rs`). They are not part of CI.
- **GPUI/CI**: `optimus-gpui` is checked on Windows in the `gpui` CI job, which also builds and uploads a portable ZIP artifact; the Linux Rust job excludes it because GPUI needs platform graphics libraries. `cargo test --workspace` locally includes its library tests (`value_text`, CSV/recent/export helpers, token clamping).
- **Packaging**: `make package` runs `scripts/package.ps1` (Windows ZIP) or `scripts/package.sh` (Unix tarball) and stages a versioned folder under `dist/` with `optimus`, `README.md`, `optimus.toml`, and `README-PORTABLE.md`. `make bundle` = `lint → test → build-release → package`.
- **GPUI extras**: recent files persist to `{cache_dir}/recent.json`; `optimus <file.pdf>` opens a document at startup; Export CSV writes batch rows (`file,status,cached,fields,layout_id,<fields>`) or single-record rows; the layout preview is a scaled span map (no PDF rasterization).
- **Test fixtures**: Live PDFs in `optimus-core/tests/fixtures/` (`invoice.pdf`, `report.pdf`, `form.pdf`). Integration tests reference them at runtime.
