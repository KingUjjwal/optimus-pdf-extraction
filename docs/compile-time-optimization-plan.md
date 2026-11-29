# Optimus — Dependency Pruning & Compile-Time Optimization Plan

> **Goal:** Eliminate unused/redundant dependencies, trim heavy feature flags, decouple GUI/Arrow build graphs, replace `sled` with lock-free filesystem storage, and tune Cargo/linker/CI settings without regressing runtime performance, correctness, or CI.
> **Baseline (measured 2026-11-29):** 868 unique crates in the workspace dependency graph (`gpui-kit` = 530, `pdf_oxide` = 191, `wasmtime` = 187, `reqwest` = 136, `arrow` = 91, `criterion` = 78, `lopdf` = 77, `sled` = 27, `tokio` = 25); `target/` = 53.55 GB (7,206 files in `target/debug/deps`); `MSVC LNK1102: out of memory` forcing `-j 1` on Windows test runs.

---

## Phase 1 — Remove Unused & Redundant Dependencies

### 1.1 Drop zero-usage crate dependencies
Remove entries verified to have zero references across `src/`, `tests/`, `benches/`, `examples/`, and `fuzz/`:
- Root `Cargo.toml` (`[workspace.dependencies]`): remove `thiserror = "1.0"`.
- `optimus-core/Cargo.toml`: remove `serde_json`.
- `optimus-router/Cargo.toml`: remove `serde_json` and `anyhow`.
- `optimus-agent/Cargo.toml`: remove `log`.
- `optimus-cli/Cargo.toml`: remove `serde`.
- `optimus-gpui/Cargo.toml`: remove `anyhow`.

### 1.2 Prune lightly used / redundant dependencies
- **`memmap2` in `optimus-core`:**
  - Only used by `pub fn ingest_pdf` and `ExtractionError::MmapError` (`optimus-core/src/lib.rs:1, 31, 41, 51, 127-131`), which has 0 callers across the workspace, `fuzz/`, and `legacy/`.
  - Action: remove `ingest_pdf`, `ExtractionError::MmapError`, and `memmap2` from `optimus-core/Cargo.toml` and root `[workspace.dependencies]`; update stale docs (`README.md:54, 299` and `docs.html:379, 387, 776`).
- **`log` in `optimus-core`:**
  - Only 3 `log::warn!` calls in `optimus-core/src/lib.rs:210, 219, 248`, while `optimus-core` already depends on `tracing`.
  - Action: replace `log::warn!` with `tracing::warn!` and remove `log` from `optimus-core/Cargo.toml` and root `[workspace.dependencies]`.
- **`parking_lot` in `optimus-runtime`:**
  - Only used for `WasmHost::module_cache` (`parking_lot::RwLock`, `optimus-runtime/src/lib.rs:99`) and `SLED_LOCK` (`lib.rs:247`, which disappears when `sled` is removed in Phase 3.2).
  - Action: switch `module_cache` to `std::sync::RwLock` (recovering poisoned locks with `.unwrap_or_else(|e| e.into_inner())` if needed) and remove `parking_lot` from `optimus-runtime/Cargo.toml` and root `[workspace.dependencies]`. Together with Phase 2.3 (`tokio`) and Phase 3.2 (`sled`), all `parking_lot` crates disappear from non-GUI builds.
- **`notify` version alignment (`6.1` -> `8`):**
  - `optimus-cli` uses `notify = "6.1"`, pulling an extra `windows-sys v0.48.0` alongside the workspace's `v0.61.2`, while `gpui-kit` already pulls `notify v8.2.2`.
  - Verified `optimus-cli/src/commands.rs:441-524` (`recommended_watcher`, `RecursiveMode::Recursive`, `EventKind::Access(AccessKind::Close(_))`, `EventKind::Create(_)`) is source-compatible with `notify 8.2.2`.
  - Action: bump `notify` in root `[workspace.dependencies]` to `"8"`.
- **`dotenv` in `optimus-agent` `[dev-dependencies]`:**
  - Unmaintained (`RUSTSEC-2021-0141`) and used only for `dotenv::dotenv().ok()` in `optimus-agent/examples/test_llm.rs:5` and `test_schema_inference.rs:6` (0 tests).
  - Action: replace with a tiny inline `.env` loader helper in the 2 examples and remove `dotenv` from `optimus-agent/Cargo.toml`.
- **`rand` version alignment (`0.8` -> `0.10`):**
  - `Cargo.lock` currently compiles 3 versions of `rand` (`0.8.6`, `0.9.5`, `0.10.2`). `rand 0.8` is only used in 3 benchmarks (`optimus-core/benches/{ascii_grid,spatial_graph}.rs`, `optimus-router/benches/anchor_bench.rs`).
  - Action: bump `rand = "0.10"` in root `[workspace.dependencies]` (matching `lopdf 0.45.0`) and update `rand::thread_rng()` / `rng.gen_range(...)` to `rand::rng()` / `rand::RngExt::random_range(...)`, eliminating `rand 0.8.6`, `rand_chacha 0.3.1`, and `rand_core 0.6.4` from non-GUI builds.
- **Explicitly kept (audited, removing saves 0 crates or breaks `dyn` dispatch):**
  - Keep `async-trait` (`optimus-agent`): `LlmProvider` uses `&dyn LlmProvider` / `Box<dyn LlmProvider>`, which native AFIT does not support.
  - Keep `regex` (`optimus-router`), `chrono` (`optimus-agent`), and `tempfile` (`optimus-core`): `regex` and `chrono` are already unconditionally pulled by `pdf_oxide`, and `tempfile` is actively used by `extract_spans_from_bytes` (`classify.rs:172`, tests, `fuzz`).
  - Keep `toml = "0.8"` (`optimus-agent`): required for `optimus.toml` (once Phase 2.1 drops `wasmtime/cache`, duplicate `toml 1.1.6` leaves non-GUI builds).

---

## Phase 2 — Trim Heavy Feature Flags

### 2.1 `wasmtime` (187 crates -> minimal runtime + Cranelift JIT)
- Currently: `wasmtime = "49.0"` in `Cargo.toml` enables all **26 default features** (`component-model`, `component-model-async`, `wit-parser`, `wat`, `gc*`, `coredump`, `debug*`, `profiling`, `stack-switching`, `threads`, `async`, `cache`, `addr2line`, `demangle`, `backtrace`, `compile-time-builtins`, `pooling-allocator`, etc.).
- Both `optimus-agent/src/compiler.rs` and `optimus-runtime/src/lib.rs` use `Config` (`cranelift_opt_level`, `memory_reservation`, `consume_fuel`), `Engine`, `Module::new`, `Store::set_fuel`, `Linker`, `Instance`, `Memory`, `TypedFunc`, **and convert `wasmtime::Error` into `anyhow::Error` via `?`** (note: `wasmtime::Error` does *not* implement `core::error::Error`; `impl From<Error> for anyhow::Error` requires `feature = "anyhow"`).
- Action: in root `Cargo.toml`:
  ```toml
  wasmtime = { version = "49.0", default-features = false, features = [
      "cranelift",
      "runtime",
      "std",
      "parallel-compilation",
      "anyhow",
  ] }
  ```
- Cascading win: eliminates `wasmtime-internal-component-macro`, `wit-component`, `wit-parser`, `wast`, `wasm-compose`, `addr2line`, `fxprof-processed-profile`, `ittapi`, `futures-macro`, and `toml 1.1.6` from non-GUI builds. (`gimli` and `wasm-encoder` remain: Cranelift/`wasmtime-environ` depend on them unconditionally.)

### 2.2 `arrow` -> direct sub-crates + opt-out in `optimus-gpui` (91 crates -> smaller CLI/runtime, 0 in `optimus-gpui`)
- Currently: `arrow = { version = "60.0", features = ["ipc"] }` compiles `default = ["csv", "ipc", "json"]` **plus** `arrow`'s unconditional dependencies (`arrow-arith`, `arrow-cast`, `arrow-ord`, `arrow-row`, `arrow-select`, `arrow-string`).
- Actual usage:
  - `optimus-runtime/src/lib.rs`: `arrow_array::{ArrayRef, RecordBatch, StringBuilder}` and `arrow_schema::{DataType, Field, Schema}` in `process_pdfs_streaming`, `build_arrow_record_batch`, `build_arrow_batch_from_records`, `build_dynamic_arrow_batch` (note: `process_pdfs_parallel` does **not** use Arrow).
  - `optimus-cli/src/commands.rs:22, 63`: `arrow_ipc::writer::FileWriter`.
  - `optimus-gpui`: **0 Arrow usage** (`main.rs:28`, `pipeline.rs:22` only use `WasmHost` and `parse_extracted_with_confidence`).
- Action (default-on `arrow` in `optimus-runtime`, opt-out in `optimus-gpui` so `cargo test --workspace` and CI never silently skip Arrow tests):
  1. Replace `arrow` in root `[workspace.dependencies]` with:
     ```toml
     arrow-array = "60.0"
     arrow-schema = "60.0"
     arrow-ipc = { version = "60.0", default-features = false }
     optimus-runtime = { path = "optimus-runtime", default-features = false }
     ```
     *(Setting `default-features = false` at the workspace root is required on Cargo `edition = "2021"` / `< 1.99`: member crates cannot override `default-features = true` inherited from `[workspace.dependencies]`.)*
  2. In `optimus-runtime/Cargo.toml`:
     ```toml
     [features]
     default = ["arrow"]
     arrow = ["dep:arrow-array", "dep:arrow-schema"]
     ```
     with `arrow-array = { workspace = true, optional = true }` and `arrow-schema = { workspace = true, optional = true }`. (Standalone `cargo test -p optimus-runtime` still uses `default = ["arrow"]` and runs all Arrow tests.)
  3. Gate `use arrow_array::...`, `use arrow_schema::...`, `process_pdfs_streaming`, `build_arrow_record_batch`, `build_arrow_batch_from_records`, `build_dynamic_arrow_batch`, and the Arrow unit/integration tests (`optimus-runtime/src/lib.rs:775-777, 782-799, 831-852`; `optimus-runtime/tests/integration_test.rs:6, 49-51`) with `#[cfg(feature = "arrow")]`. Leave `process_pdfs_parallel` **ungated**.
  4. In `optimus-cli/Cargo.toml`, enable Arrow explicitly (`optimus-runtime = { workspace = true, features = ["arrow"] }` and `arrow-ipc = { workspace = true }`), update `optimus-runtime/src/lib.rs` imports to `arrow_array::*` / `arrow_schema::*`, and update `optimus-cli/src/commands.rs` to `arrow_ipc::writer::FileWriter`.
  5. In `optimus-gpui/Cargo.toml`, keep `optimus-runtime = { workspace = true }` — because `[workspace.dependencies]` sets `default-features = false`, `optimus-gpui` inherits no `arrow` feature and compiles **0 Arrow crates**.

### 2.3 `tokio` (`full` -> minimal features)
- Currently: `tokio = { version = "1.35", features = ["full"] }`.
- Note: `reqwest 0.13.3` unconditionally enables `tokio/net`, `tokio/time`, and (via `native-tls`) `tokio/io-util`. However `"full"` also pulls unused `fs`, `io-std`, `signal`, and `tokio/parking_lot` (`parking_lot v0.12.5`).
- Action: in root `Cargo.toml`, change `"full"` to `["rt-multi-thread", "macros", "sync", "time", "process", "net", "io-util"]`.

### 2.4 `lopdf`, `pdf_oxide`, `rstar`, `reqwest`, `criterion`, `proptest`
- **`lopdf` (`optimus-core/Cargo.toml:16`):** Change to `lopdf = { version = "0.45", default-features = false }` (drops `chrono-clock` and `rayon` in `lopdf`; verified `classify.rs` works sequentially).
- **`pdf_oxide` (`optimus-core/Cargo.toml:9`):** Change to `pdf_oxide = { version = "=0.3.77", default-features = false, features = ["legacy-crypto"] }` (drops `icc` / `qcms` color-management engine while keeping legacy RC4/MD5 PDF support; verify all PDF fixtures pass).
- **`rstar` (`Cargo.toml:53`):** Drop unused `features = ["serde"]` -> `rstar = "0.12"` (`RTree<RTreeSpan>` is strictly an in-memory temporary).
- **`reqwest` (`Cargo.toml:42-48`):** Drop `"charset"` (LLM APIs are UTF-8 JSON; removes `mime`) and `"system-proxy"` (unless corporate OS proxy auto-detection is explicitly needed; removes `windows-registry` on Windows / `system-configuration` on macOS). Keep `"http2"` unless verified all target LLM providers are fine with HTTP/1.1.
- **`criterion` (`Cargo.toml:65`):** Change to `criterion = { version = "0.5", default-features = false, features = ["cargo_bench_support"] }` (drops `plotters` from `--all-targets` clippy and bench builds; note `criterion-plot` and `itertools 0.10.5` remain unconditional in `criterion 0.5.1`).
- **`proptest` (`Cargo.toml:67`):** Change to `proptest = { version = "1.4", default-features = false, features = ["std"] }` (drops `rusty-fork`, `wait-timeout`, `bit-set`, and `bit-vec` from `cargo test` / `--all-targets`; `rand 0.9` / `rand_chacha 0.9` remain unconditional in `proptest`, and the 3 `proptest!` blocks (9 tests) in `optimus-core` work with `std` alone).

---

## Phase 3 — Eliminate `sled` & Validation Overhead

### 3.1 Replace `sled` with lock-free filesystem cache (`optimus-router`, `optimus-agent`, `optimus-runtime`, `optimus-cli`, `optimus-gpui`)
- Currently: `optimus-router::LayoutDb` wraps `sled::Db` to store `layout_id -> wasm_bytes`, even though `compiler.rs:1354` already writes `{cache_dir}/{layout_id}.wasm`, `manifest.json`, `source.rs`, and `compile_attempts.json`. `sled` forces an exclusive OS file lock per `cache_dir` (requiring `SLED_LOCK` across Rayon workers in `optimus-runtime/src/lib.rs:247-258` and blocking concurrent CLI + GPUI runs), duplicates WASM writes, and is the sole source of duplicate `parking_lot v0.11.2`, `fxhash`, `instant`, `fs2`, and (with Phase 2.1) `winapi v0.3.9`.
- Action:
  1. Remove `sled` from `optimus-router/Cargo.toml` and root `[workspace.dependencies]`. Move `tempfile = { workspace = true }` from `[dev-dependencies]` to `[dependencies]` in both `optimus-router/Cargo.toml` and `optimus-agent/Cargo.toml` (0 new workspace crates, since `optimus-core` already depends on `tempfile`).
  2. Re-implement `LayoutDb` in `optimus-router/src/lib.rs` as a thin, lock-free directory-backed store over `{cache_dir}/{layout_id}.wasm`:
     - `open(path)` records `path` without unconditionally calling `fs::create_dir_all(path)` (so read-only/delete callers like `cache_list`, `cache_clear`, `cache_delete`, `collect_cache_entries` never silently create empty cache directories, and `cache_list` still reports `"No cache found"` when `!path.exists()`).
     - `store`, `lookup`, `contains`, `remove` validate `is_valid_layout_id(layout_id)` (returning `io::ErrorKind::InvalidInput` on non-canonical IDs to prevent path traversal). `store` creates `self.path` via `fs::create_dir_all` if needed and writes atomically via `tempfile::NamedTempFile::new_in(&self.path)` -> `write_all` + `flush` -> `.persist(&wasm_path)` (uses `MOVEFILE_REPLACE_EXISTING` on Windows so concurrent readers never observe partial `.wasm` files).
     - `list_layouts` scans `{cache_dir}/*.wasm` filtered by `is_valid_layout_id` (returning `Vec::new()` when the directory does not exist).
     - Remove `sled_ok` outright from `LayoutHealth` (which already carries `wasm_ok`, `manifest_ok`, `source_ok`).
     - Update `is_layout_cached` (`optimus-router/src/lib.rs:485-502`) to remove the `LayoutDb::open` fallback and simplify `is_layout_cached_with_db` (`:507-518`) to delegate cleanly.
     - Update `LayoutDb::repair_layout` (`optimus-router/src/lib.rs:409-461`): without `sled`, missing `.wasm` cannot be restored; if `!health.wasm_ok` or the `.wasm` file lacks the `b"\0asm"` magic header, delete `{layout_id}.wasm` + `artifact_dir` and return `Err`.
  3. Make `optimus-agent/src/compiler.rs:1354-1355` write `final_wasm_path` atomically via `tempfile::NamedTempFile::new_in(cache_dir)` -> `.persist(&final_wasm_path)` too, since it becomes the sole production `.wasm` writer.
  4. Remove `SLED_LOCK`, `sync_layout_to_db`, and `sled` fallback branches in `optimus-runtime/src/lib.rs` (`247-302`), plus redundant `LayoutDb::store` double-writes in `optimus-gpui/src/pipeline.rs:385` and `optimus-cli/src/commands.rs:287`.
  5. In `optimus-cli/src/commands.rs`: handle `!cache.exists()` cleanly in `cache_list` / `status` / `benchmark`; update `cache_list` (`:71-84`) to use `collect_all_layout_ids` (unioning `db.list_layouts()` + `discover_disk_layouts(cache)` so `manifest.json`-only disk layouts like `cache_inspect_and_status_succeed_with_disk_and_db_layouts` appear); simplify `status` (`:317-340`); and replace redundant `db.remove(id)` calls in `cache_clear` (`:87-91`), `cache_delete` (`:218-220`), and `optimus-gpui/src/main.rs:27, 333-343` (`delete_cache_entry`) with direct `.wasm` + `artifact_dir` deletion.
  6. Update `sled`-specific tests in `optimus-router/src/lib.rs`, `optimus-runtime/src/lib.rs`, `optimus-cli/src/commands.rs`, and `optimus-runtime/tests/integration_test.rs:366-393` (and verify non-canonical keys like `"legacy-key"` / `"../etc/passwd"` are rejected by `store`/`lookup`).

### 3.2 `wasmtime` in `optimus-agent`
- Keep `wasmtime` in `optimus-agent` (with Phase 2.1's trimmed 5-feature set) because `optimus-runtime` depends on `optimus-agent` and `optimus-eval` depends on `optimus-agent` without `optimus-runtime`.
- Optional bonus (runtime compile-loop speedup): `compiler.rs:638, 1263, 1520` currently JIT-compiles the `.wasm` via `wasmtime::Module::new` in `wasm_exports()` and then JIT-compiles it a second time in `run_wasm_module()` (`:883, 1527`); reusing the compiled `Module` halves validation JIT overhead.

---

## Phase 4 — Workspace Defaults, Profiles, Linker & CI/Makefile Hygiene

### 4.1 Exclude `optimus-gpui` from `default-members`
- `optimus-gpui` pulls 530 of 868 workspace crates. Adding `default-members` in root `Cargo.toml`:
  ```toml
  default-members = [
      "optimus-core",
      "optimus-guest",
      "optimus-router",
      "optimus-agent",
      "optimus-runtime",
      "optimus-cli",
      "optimus-eval",
  ]
  ```
- Effect: bare `cargo check`, `cargo clippy`, and `cargo test` skip the 530-crate GUI stack, while `make dev-ui`, `cargo run -p optimus-gpui`, `cargo build --workspace`, and CI (`--workspace --exclude optimus-gpui` / `-p optimus-gpui`) continue working identically.
- `Makefile` updates:
  - Keep `--workspace` on `build`, `build-release`, `release`, `package`, `bundle`, and `test-all` (required because `scripts/package.ps1` and `scripts/package.sh` package `optimus.exe` / `optimus`).
  - Add fast non-GUI targets `check-core` (`$(CARGO) check`), `clippy-core` (`$(CARGO) clippy --all-targets -- -D warnings`), and `test-core` (`$(CARGO) test` with `-j 1` on Windows if needed) that honor `default-members`.
  - Add `-j 1` (or `CARGO_BUILD_JOBS=1` on Windows) to `Makefile`'s `test` / `test-unit` / `test-integration` targets to match `AGENTS.md`'s `LNK1102` guidance when `lld-link` isn't active.

### 4.2 Trim dev/test debuginfo
- Add to root `Cargo.toml` (only affects dev/test builds; `[profile.release]` and `[profile.bench]` keep `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, and `compiler.rs`'s isolated `[workspace]` temp crate is unaffected):
  ```toml
  [profile.dev]
  debug = "line-tables-only"

  [profile.dev.package."*"]
  debug = 0
  ```
- Cuts PDB size, disk I/O, and link times dramatically while keeping workspace file/line numbers in panics and backtraces.
- Trade-off: third-party stack frames in `RUST_BACKTRACE=1` lose `file:line`, and step-debugging locals requires `CARGO_PROFILE_DEV_DEBUG=2`.

### 4.3 Windows `lld-link` setup (do NOT hardcode `rust-lld.exe` in committed `.cargo/config.toml`)
- `rust-lld.exe` (`lib\rustlib\x86_64-pc-windows-msvc\bin\rust-lld.exe`) and `gcc-ld\lld-link.exe` are **not on `PATH`**, and passing `-C link-arg=-flavor` aborts `rust-lld.exe` because `rustc` appends `link-arg` after `/NOLOGO`. Also root `.cargo/config.toml` is walked by `compiler.rs`'s `./optimus_cache/temp_crate_*` (`wasm32-unknown-unknown`) builds, so global `[build] rustflags` must never be added there.
- Safe Action:
  1. Keep `.cargo/config.toml` free of machine-specific paths or global `rustflags`. Document in `.cargo/config.toml` / `AGENTS.md` how Windows devs can opt into the bundled `lld-link.exe` wrapper in `~/.cargo/config.toml` (no `-flavor` flags needed):
     ```toml
     [target.x86_64-pc-windows-msvc]
     linker = "C:/Users/<you>/.rustup/toolchains/stable-x86_64-pc-windows-msvc/lib/rustlib/x86_64-pc-windows-msvc/bin/gcc-ld/lld-link.exe"
     ```
  2. In `.github/workflows/ci.yml` (`gpui` job on `windows-latest`), prepend `$(rustc --print sysroot)\lib\rustlib\x86_64-pc-windows-msvc\bin\gcc-ld` to `PATH` and set `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link.exe` so CI gets fast LLD linking portably.

### 4.4 CI audit tightening
- In `.github/workflows/ci.yml:72`, replace `cargo audit || true` with `cargo audit --ignore RUSTSEC-2026-0187` so only the tracked `lopdf` advisory is ignored while real new advisories fail CI.

---

## Verification & Measurement Plan
1. **Baseline (before edits, identical scopes):** record cold/warm `--timings` and crate counts for:
   - `cargo check -p optimus-cli --timings`
   - `cargo check -p optimus-gpui --timings`
   - `cargo check --workspace --timings`
2. **Clean & verify after edits:** run `cargo clean` (reclaiming the 53.55 GB `target/`) and re-run the exact same 3 `--timings` commands plus `cargo tree --workspace --prefix none` crate count.
3. **Full validation suite:**
   - `cargo fmt --all -- --check`
   - `cargo clippy --workspace --exclude optimus-gpui --all-targets -- -D warnings`
   - `cargo test --workspace --exclude optimus-gpui` (and `cargo check -p optimus-runtime --no-default-features` + `cargo test -p optimus-runtime --no-default-features`)
   - `cargo bench --no-run` (all 3 benches: `spatial_graph`, `ascii_grid`, `anchor_bench`)
   - `cargo clippy -p optimus-gpui --all-targets -- -D warnings`
   - `cargo test -p optimus-gpui`
   - `cargo build -p optimus-gpui --release`
   - `cargo run -p optimus-eval`
   - `cargo audit --ignore RUSTSEC-2026-0187` (if `cargo-audit` is installed)

---

## Status

_Executed 2026-11-29._ The plan body above is the approved design and is not rewritten; this section records the outcome.

Waves: (1) dependency/feature pruning (Phases 1-2), (2) `sled` → filesystem cache (Phase 3), (3) profiles/Makefile/CI/linker (Phase 4), (4) adversarial review of the combined diff.

### Dependency graph (unique `name + version` entries)

Measured with `cargo tree <scope> --prefix none | sort -u | count`. The baseline was measured from a detached `git worktree` at HEAD with the identical command and reproduces the plan's 868 exactly.

| Scope | Before | After | Delta |
|---|---:|---:|---:|
| workspace | 868 | 785 | −83 (−9.6%) |
| `optimus-gpui` | 811 | 727 | −84 (−10.4%) |
| `optimus-cli` | 519 | 423 | −96 (−18.5%) |
| `optimus-runtime` | 499 | 400 | −99 (−19.8%) |
| `optimus-agent` | 425 | 369 | −56 (−13.2%) |
| `optimus-eval` | 426 | 371 | −55 (−12.9%) |
| `optimus-core` | 244 | 225 | −19 (−7.8%) |

Crates that left the non-GUI build graph: `sled`, `memmap2`, `parking_lot`, `dotenv`, `wit-parser`, `wast`, `wasm-compose`, `wat`, `ittapi`, `addr2line`, `fxprof-processed-profile`, `wasmtime-internal-component-macro`, `csv`, `rand 0.8`/`rand_chacha 0.3`, `windows-sys 0.48`, `thiserror 1.x`, `toml 1.1.6`, `tokio/parking_lot`. Some remain in `Cargo.lock` only as GUI/platform transitives: `memmap2`/`parking_lot` (`gpui-kit`), `rand 0.8` (`phf`/`markup5ever`), `toml 1.1.6` (`embed-resource`). `gimli` and `wasm-encoder` remain in every build via Cranelift/`wasmtime-environ`; `chrono`/`encoding_rs`/`rayon` remain via `pdf_oxide`.

### Validation (all passing on Windows, 2026-11-29)

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --exclude optimus-gpui --all-targets -- -D warnings`
- `cargo test --workspace --exclude optimus-gpui -j 1` → **237 passed, 2 ignored** (core 44+8, agent 99+1, cli 14, guest 23, router 22+2, runtime 9+10+3, eval 2)
- `cargo check` / `cargo test -j 1` bare (`default-members`, no GPUI)
- `cargo check`/`cargo test -p optimus-runtime --no-default-features` (6 lib + 10 integration + 3 pdf_fixture; Arrow-gated tests excluded)
- `cargo metadata --locked`
- `cargo bench --no-run` (all three benches)
- `cargo clippy`/`cargo test -p optimus-gpui` (22 lib + 4 bin = 26)
- `cargo build -p optimus-gpui --release`
- `cargo run -p optimus-eval` → F1 1.000 / KV 1.000 on `form`, `invoice`, `report` (confirms dropping `pdf_oxide/icc` did not change extraction)
- `cargo tree -p optimus-gpui -e features` → zero `arrow` crates
- **263 runnable tests total** (237 non-GUI + 26 GPUI), 2 live-LLM tests ignored by default

`cargo audit --ignore RUSTSEC-2026-0187` was skipped locally (cargo-audit is not installed); CI runs it.

`--timings` before/after were not captured: a fair cold comparison needs a clean `target/` on both trees (the baseline worktree has no build artifacts, and `cargo clean` would discard the current 53 GB incremental state).

### Adversarial review — fixed

- **Corrupt-but-plausible `.wasm` was unrecoverable** (HIGH): `is_layout_cached` accepted any non-empty file and `load_cached_wasm` only checked 4 magic bytes, so a truncated module failed every extraction. The runtime now JIT-validates the cached bytes through `WasmHost::precompile` (which also checks the `memory`/`alloc`/`extract`/`free_buf` ABI), prunes the entry and recompiles once. Header checks now require `\0asm\x01\0\0\0` (8 bytes) in both `LayoutDb::repair_layout` and `load_cached_wasm`.
- **Windows replace contention** (HIGH, found by a new contention test): concurrent `persist` over one `.wasm` can fail with `ERROR_ACCESS_DENIED`. Both writers retry briefly (2→32 ms, 6 attempts).
- **Crash safety** (MEDIUM): `sync_all` before publishing `.wasm` and `manifest.json`; `manifest.json` (the cache-validity gate) is now written atomically too.
- **CLI error honesty** (MEDIUM): `cache clear`/`cache delete` return errors instead of printing success when deletion fails; `ingest` now also requires a current manifest.
- **Consistency** (LOW): 0-byte files are cache misses in `lookup` as well, `<64hex>.wasm` directories are not listed, `manifest_cache_current` rejects non-canonical ids, and `repair_layout`'s doc no longer claims to restore.
- **Tests added**: overwrite-over-existing, 8-thread same-key contention, empty file, truncated-header repair, directory named like a module, and corrupt-cache self-heal.
- **JIT double-compile regression** (HIGH, introduced by the corrupt-cache fix and caught in review): `precompile` now blake3-guards the process-wide module cache, so a batch of N documents sharing one layout JITs once instead of N times.
- **Cache-hit detection tightened**: `is_layout_cached`/`validate_layout` require the 8-byte `\0asm\x01\0\0\0` header (previously any non-empty file counted), so `ingest`/GPUI no longer treat placeholders or junk as cached. `precompile` also checks that `memory` is a memory export and the other three are functions.
- **CLI honesty**: `status` reports `wasm:`/`manifest-only:` (the stale `db:` label and the unreachable invalid-id branch are gone), list/status/benchmark use `is_dir()`, and `cache delete` removes the `.wasm` before the artifact directory.
- **GPUI wrong-graph extraction fixed** (pre-existing BLOCKER found by review): `pipeline::extract` now takes the current document's `flat_graph` (manifest graph only as a fallback when no document is loaded), and all four call sites pass it. Previously a second document sharing a layout id was extracted against the first document's span values.

### Follow-up hardening (loop 2, 2026-11-29)

Three reviewers audited the combined diff a second time, then a worker→review loop closed the remaining gaps:

- **Cross-process compile serialization**: a per-layout advisory lock at `{cache_dir}/{layout_id}.lock` (`std::fs::File::try_lock`, async 25→500 ms backoff, 30-minute budget) is held across compile + atomic publish. Filesystems without advisory locks (`ENOLCK`/`ENOTSUP`/`ERROR_NOT_SUPPORTED`) degrade to the previous behaviour with a `warn!`; other errors fail closed. `.lock` files are never deleted or listed.
- **Manifest ↔ module binding**: `manifest.json` carries `wasm_blake3` and `CACHE_VERSION` is 6, so every pre-hash manifest is stale. `manifest_wasm_matches`/`manifest_json_wasm_matches` fail closed on malformed manifests; runtime, GPUI, CLI `ingest` and `benchmark` verify the binding, and a mismatch is a cache miss that recompiles. Readers no longer delete artifacts outside the compile lock — the recompile prunes them under it.
- **One atomic writer**: `optimus-core::fs_util` provides `staging_tempfile` (Unix `0o666 & !umask`, so a default umask publishes 0644 instead of tempfile's 0600) and `sweep_stale_temp_files` (`.tmp*` regular files, 6 h age gate). The compiler (`.wasm`, `manifest.json`, `source.rs`, `compile_attempts.json`) and `LayoutDb::store` share them; the compiler is the only production `.wasm` writer.
- **CLI cache UX**: `cache delete` accepts a unique hex prefix, resolves partially-written artifact dirs, reports "nothing to delete" for unknown ids, and prints distinct ambiguity previews; `ingest`/`benchmark` enforce the byte binding.
- **Docs**: `docs.html` retires (not deletes) the Tauri/SolidJS content, restores the live `make dev`/`make build` rows, documents `optimus-eval`/`optimus-gpui`, and fixes three pre-existing JS defects so all 53 nav pages render; README counts/locations corrected.
- **GPUI tests**: `collect_cache_entries` union/dedupe/negative matrix (including manifest-less and non-canonical directories and the no-create invariant) and `extract` rejecting a manifest mismatch before JIT.

### Known residuals (deliberately not changed)

- **GPUI single-document mismatch is a manual recovery**: `pipeline::extract` returns "does not match its manifest — recompile" and does not auto-compile; the stepper can still show Compile as done until the user recompiles from the Schema tab. Batch runs self-heal because `run_batch` falls through to compile.
- `run_batch` pays one schema-discovery LLM call after a cached-extract mismatch instead of reusing `cached_details.manifest.schema`.
- The runtime parses `manifest.json` twice per cache hit (`manifest_cache_current` + `manifest_wasm_matches`), ~0.1–0.3 ms/doc for the 76 KB manifests measured here.
- A whole-cache `cache clear` can unlink a held `.lock` on Windows/POSIX; the holder keeps an orphaned lock while a new process creates a fresh one. Accepted because the cache is being destroyed.
- Filesystems without advisory locks degrade to pre-T1 behaviour with a warning; Unixes outside the errno table fail closed.
- One 0-byte `{layout_id}.lock` per compiled layout remains until `cache clear` (never listed).
- The Unix staging mode is `0o666 & !umask`: a hardened `umask 077` still yields `0600`; shared multi-user caches need a cooperative umask.
- `docs.html` aggregate headline stats (`sourceFiles`, `structs`, `functions`, `components`, `tauriCommands`) are stale; per-crate pages are current.
- Legacy v5 manifests without `wasm_blake3` are accepted by `manifest_wasm_matches`, but `CACHE_VERSION=6` makes them stale, so the pipeline recompiles with a bound hash.
