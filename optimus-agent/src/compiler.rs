//! WASM extraction-module compilation: codegen, temp crate, cargo build,
//! validation/fix loop, and the atomic artifact publish.
//!
//! Staging-file permissions and stale `.tmp*` sweeping are delegated to
//! `optimus_core::fs_util` (`staging_tempfile` / `sweep_stale_temp_files`) so
//! the compiler and the router's `LayoutDb::store` share one implementation.

use crate::codegen;
use crate::config::{CompilationConfig, CostTracker, TokenUsage};
use crate::llm::LlmProvider;
use crate::observability::{record_llm_call, LlmCallHistory, LlmCallRecord, LlmCallType};
use crate::templates;
use anyhow::{anyhow, Result};
use optimus_core::{SpatialGraph, TextSpan};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;

/// Per-layout async lock. The temp crate/target paths are namespaced by
/// `layout_id`, so re-entrant compiles of the same layout must serialize; the
/// names only stop concurrent layouts from clobbering each other's artifacts —
/// cargo's exclusive target-dir lock still serializes their build phase. (The
/// old global lock serialized every compile behind every LLM fix call.)
fn layout_compile_lock(layout_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().expect("layout lock map poisoned");
    guard
        .entry(layout_id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

// Cross-process compile serialization for one layout.
//
// `layout_compile_lock` only serializes tasks inside this process; the CLI and
// the desktop app could otherwise compile the *same* layout at the same time
// and interleave the layout-keyed scratch crate / `.wasm` paths. The advisory
// `{cache_dir}/{layout_id}.lock` file lock closes that gap.
//
// The lock is per-layout, but that only prevents artifact clobbering: every
// layout shares one `CARGO_TARGET_DIR`, and cargo holds an exclusive lock on it,
// so the build phase is serialized across layouts anyway (codegen and LLM calls
// can still overlap).
//
// `.lock` files are never deleted by the compiler: unlinking one while another
// process waits would hand out two locks for the same layout. A 0-byte `.lock`
// per compiled layout therefore remains until `cache clear`; that is harmless
// and no cache listing surfaces it. A whole-cache clear *can* unlink a held lock
// (Windows and POSIX both allow it); that is accepted because the cache is being
// destroyed anyway, artifacts included.
//
// `COMPILE_LOCK_TIMEOUT` bounds how long a compile waits for another process
// before failing instead of hanging the caller (desktop UI or a CLI run). The
// budget must comfortably exceed a legitimate holder: one logical LLM call can
// spend 3x180 s and a compile can make several of them plus cargo builds.
const COMPILE_LOCK_TIMEOUT: Duration = Duration::from_secs(1800);
const COMPILE_LOCK_INITIAL_BACKOFF: Duration = Duration::from_millis(25);
const COMPILE_LOCK_MAX_BACKOFF: Duration = Duration::from_millis(500);

/// Path of the advisory cross-process compile lock: `{cache_dir}/{layout_id}.lock`.
///
/// Validates the id before joining it into a cache path (the same guard covers
/// every other compiler-owned path), so `../evil` or a truncated id can never
/// escape the cache dir.
fn compile_lock_path(cache_dir: &Path, layout_id: &str) -> Result<PathBuf> {
    if !is_canonical_layout_id(layout_id) {
        return Err(anyhow!("invalid layout id: {}", layout_id));
    }
    Ok(cache_dir.join(format!("{}.lock", layout_id)))
}

/// True when the OS/filesystem reports that advisory locking is not supported
/// (some network and FUSE mounts). Those failures degrade to compiling without
/// the cross-process lock instead of failing every compile on such a cache dir.
fn lock_unsupported(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    {
        // ENOLCK / ENOSYS / EOPNOTSUPP errno tables. Only Linux/Android and
        // Darwin are listed because their numbers differ from the BSDs; other
        // Unixes fall back to `ErrorKind::Unsupported` above and fail closed
        // (an unsupported-lock error there fails the compile instead of
        // silently skipping the lock).
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let unsupported: &[i32] = &[37, 38, 95];
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let unsupported: &[i32] = &[77, 78, 102];
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )))]
        let unsupported: &[i32] = &[];
        matches!(e.raw_os_error(), Some(raw) if unsupported.contains(&raw))
    }
    #[cfg(windows)]
    {
        // ERROR_NOT_SUPPORTED
        e.raw_os_error() == Some(50)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = e;
        false
    }
}

/// Acquires the advisory cross-process compile lock at `lock_path`.
///
/// The lock file is created on demand and **never deleted**: unlinking it while
/// another process waits would hand out two locks on two different inodes. It
/// leaves no visible cache entry because every cache scan filters `*.wasm`
/// files and layout directories.
///
/// Contention (`TryLockError::WouldBlock`) is retried with async backoff
/// (25 ms doubling, capped at 500 ms) so a waiting compile parks its task
/// instead of blocking a runtime worker. `Ok(None)` means `timeout` expired and
/// another process is still compiling this layout. Filesystems without advisory
/// locking are logged and treated as "no lock" rather than failing the compile.
async fn acquire_compile_lock_file(
    lock_path: &Path,
    timeout: Duration,
) -> std::io::Result<Option<fs::File>> {
    // `.write(true)` is required: locking a file opened read-only (or only for
    // append) is undefined / fails on Windows. Never truncate: the file is a
    // lock marker, not content, and another process may already hold it.
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut backoff = COMPILE_LOCK_INITIAL_BACKOFF;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => {
                if tokio::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(COMPILE_LOCK_MAX_BACKOFF);
            }
            Err(fs::TryLockError::Error(e)) => {
                if lock_unsupported(&e) {
                    tracing::warn!(
                        "advisory lock unsupported for {:?} ({}); compiling without cross-process serialization",
                        lock_path,
                        e
                    );
                    return Ok(Some(file));
                }
                return Err(e);
            }
        }
    }
}

/// Builds a `cargo build --target wasm32-unknown-unknown --release` command for
/// the generated temp crate, sharing a workspace-wide wasm target dir so the
/// guest stdlib/std artifacts are reused across compiles instead of rebuilt
/// from scratch for every layout. The sharing does not buy parallelism: cargo
/// holds an exclusive lock on the target dir, so the build phase of concurrent
/// layouts is serialized there.
fn cargo_wasm_build(temp_crate_dir: &Path, wasm_target_dir: &Path) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.arg("build")
        .arg("--target")
        .arg("wasm32-unknown-unknown")
        .arg("--release")
        .current_dir(temp_crate_dir)
        .env("CARGO_TARGET_DIR", wasm_target_dir);
    cmd
}

fn rustc_version_tag() -> &'static str {
    static TAG: OnceLock<String> = OnceLock::new();
    TAG.get_or_init(|| {
        std::process::Command::new("rustc")
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "unknown-rustc".to_string())
    })
}

fn guest_rlib_cache_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn ensure_guest_rlib() -> Option<PathBuf> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(GUEST_SRC.as_bytes());
    hasher.update(b"\0");
    hasher.update(rustc_version_tag().as_bytes());
    let key = &hasher.finalize().to_hex()[..16];

    let dir = std::env::temp_dir()
        .join("optimus-wasm-cache")
        .join("guest_rlib")
        .join(key);
    let rlib_path = dir.join("liboptimus_guest.rlib");
    if rlib_path.exists() {
        return Some(rlib_path);
    }

    let _guard = guest_rlib_cache_lock().lock().await;
    if rlib_path.exists() {
        return Some(rlib_path);
    }
    fs::create_dir_all(&dir).ok()?;
    let guest_rs = dir.join("optimus_guest.rs");
    persist_bytes_atomically(&dir, &guest_rs, GUEST_SRC.as_bytes()).ok()?;

    let tmp_rlib = dir.join(format!("liboptimus_guest.{}.rlib", std::process::id()));
    let output = Command::new("rustc")
        .arg("--crate-name")
        .arg("optimus_guest")
        .arg("--crate-type")
        .arg("rlib")
        .arg("--edition")
        .arg("2021")
        .arg("--target")
        .arg("wasm32-unknown-unknown")
        .arg("-C")
        .arg("opt-level=s")
        .arg("-C")
        .arg("codegen-units=1")
        .arg("-o")
        .arg(&tmp_rlib)
        .arg(&guest_rs)
        .output()
        .await
        .ok()?;
    if !output.status.success() || !tmp_rlib.exists() {
        let _ = fs::remove_file(&tmp_rlib);
        return None;
    }
    let bytes = fs::read(&tmp_rlib).ok()?;
    let _ = fs::remove_file(&tmp_rlib);
    persist_bytes_atomically(&dir, &rlib_path, &bytes).ok()?;
    Some(rlib_path)
}

fn direct_rustc_has_required_exports(wasm_path: &Path) -> bool {
    let Ok(bytes) = fs::read(wasm_path) else {
        return false;
    };
    let Ok(module) = wasmtime::Module::new(shared_engine(), &bytes) else {
        return false;
    };
    ["memory", "alloc", "extract", "free_buf"]
        .iter()
        .all(|name| module.get_export(name).is_some())
}

/// Compile `rust_code` to `{wasm_target_dir}/wasm32-unknown-unknown/release/{crate_name}.wasm`
/// directly via `rustc` + cached `liboptimus_guest.rlib` when possible, falling
/// back cleanly to `cargo_wasm_build` if direct `rustc` or its rlib/ABI checks fail.
async fn compile_wasm_fast_or_cargo(
    layout_id: &str,
    temp_crate_dir: &Path,
    wasm_target_dir: &Path,
    rust_code: &str,
) -> std::result::Result<std::process::Output, std::io::Error> {
    if !rust_code.contains("mod optimus_guest") {
        if let Some(rlib_path) = ensure_guest_rlib().await {
            let src_dir = temp_crate_dir.join("src");
            if fs::create_dir_all(&src_dir).is_ok() {
                let entry_rs = src_dir.join("direct_entry.rs");
                let direct_src = format!(
                    "extern crate optimus_guest;\n\
                     #[allow(unused_imports)]\n\
                     use optimus_guest::*;\n\
                     #[used]\n\
                     static __OPTIMUS_KEEP_ALLOC: extern \"C\" fn(usize) -> *mut u8 = optimus_guest::alloc;\n\
                     #[used]\n\
                     static __OPTIMUS_KEEP_FREE_BUF: unsafe extern \"C\" fn(*mut u8, usize) = optimus_guest::free_buf;\n\
                     {}",
                    rust_code
                );
                let out_wasm = wasm_artifact_path(wasm_target_dir, layout_id);
                if out_wasm
                    .parent()
                    .map(|p| fs::create_dir_all(p).is_ok())
                    .unwrap_or(false)
                    && fs::write(&entry_rs, direct_src).is_ok()
                {
                    if let Ok(output) = Command::new("rustc")
                        .arg("--crate-name")
                        .arg(temp_crate_name(layout_id))
                        .arg("--crate-type")
                        .arg("cdylib")
                        .arg("--edition")
                        .arg("2021")
                        .arg("--target")
                        .arg("wasm32-unknown-unknown")
                        .arg("-C")
                        .arg("opt-level=s")
                        .arg("-C")
                        .arg("codegen-units=1")
                        .arg("--extern")
                        .arg(format!("optimus_guest={}", rlib_path.display()))
                        .arg("-o")
                        .arg(&out_wasm)
                        .arg(&entry_rs)
                        .output()
                        .await
                    {
                        if output.status.success() {
                            if direct_rustc_has_required_exports(&out_wasm) {
                                return Ok(output);
                            }
                            tracing::debug!(
                                "direct rustc build lacked required ABI exports for {}; falling back to cargo",
                                crate::display_id(layout_id)
                            );
                        } else {
                            let stderr = String::from_utf8_lossy(&output.stderr);
                            // Genuine code errors (not missing extern crate) return immediately.
                            if !stderr.contains("E0463") && !stderr.contains("optimus_guest") {
                                return Ok(output);
                            }
                        }
                    }
                }
            }
        }
    }

    let _ = prepare_temp_crate(temp_crate_dir, layout_id);
    let src_dir = temp_crate_dir.join("src");
    write_guest_lib(&src_dir, rust_code).map_err(std::io::Error::other)?;
    cargo_wasm_build(temp_crate_dir, wasm_target_dir)
        .output()
        .await
}

/// Unique-per-layout Cargo package name. Every layout shares one
/// `CARGO_TARGET_DIR`, so a fixed package name (`temp_wasm_module`) let one
/// layout's build overwrite another's `*.wasm` before it was read — a silent
/// cross-layout artifact race. Namespacing the package namespaces the artifact.
fn temp_crate_name(layout_id: &str) -> String {
    let mut name = String::with_capacity(6 + layout_id.len());
    name.push_str("optw_");
    for c in layout_id.chars() {
        name.push(if c.is_ascii_alphanumeric() {
            c.to_ascii_lowercase()
        } else {
            '_'
        });
    }
    name
}

/// Canonical layout ids are 64 lowercase hex chars (BLAKE3). The compiler joins
/// the id into cache paths and deletes stale artifacts there, so an arbitrary id
/// must never reach this module.
pub(crate) fn is_canonical_layout_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Path of the wasm artifact produced for `layout_id` in the shared target dir.
fn wasm_artifact_path(wasm_target_dir: &Path, layout_id: &str) -> PathBuf {
    wasm_target_dir
        .join("wasm32-unknown-unknown/release")
        .join(format!("{}.wasm", temp_crate_name(layout_id)))
}

/// Char-boundary-safe prefix. `&s[..n]` panics when `n` splits a UTF-8
/// codepoint, and the extracted JSON passed here is arbitrary guest output.
fn truncate_chars(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Build a compact, deterministic "layout priors" hint for the LLM codegen
/// prompt: key-value pairs and transaction-table columns detected from the
/// document. The LLM trusts these instead of rediscovering geometry blind,
/// which cuts extraction-fix loops (and thus cost). Reuses precomputed
/// `DocumentFeatures` so the detectors are not re-run here.
fn build_layout_priors(features: &crate::features::DocumentFeatures) -> Option<String> {
    let mut sections: Vec<String> = Vec::new();

    if !features.key_value_pairs.is_empty() {
        let lines: Vec<String> = features
            .key_value_pairs
            .iter()
            .map(|p| format!("  {} -> {}", p.label, p.value))
            .collect();
        sections.push(format!("key_value_pairs:\n{}", lines.join("\n")));
    }

    if !features.transaction_columns.is_empty() {
        let lines: Vec<String> = features
            .transaction_columns
            .iter()
            .map(|(label, key)| format!("  {} (key={})", label, key))
            .collect();
        sections.push(format!("transaction_columns:\n{}", lines.join("\n")));
    }

    if let Some(cols) = &features.table_columns {
        if cols.len() >= 2 {
            let lines: Vec<String> = cols
                .iter()
                .map(|c| format!("  {} (x0={:.0}, x1={:.0})", c.header, c.x0, c.x1))
                .collect();
            sections.push(format!("table_columns:\n{}", lines.join("\n")));
        }
    }

    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

struct TempArtifactGuard {
    paths: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Drop for TempArtifactGuard {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = fs::remove_file(p);
        }
        for d in &self.dirs {
            let _ = fs::remove_dir_all(d);
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
/// Manifest describing a compiled WASM extraction module.
pub struct LayoutManifest {
    pub layout_id: String,
    pub schema: String,
    pub flat_graph: String,
    pub model: String,
    pub compile_attempts: u32,
    pub extraction_attempts: u32,
    pub llm_fix_count: u32,
    pub token_usage: TokenUsage,
    pub created_at: String,
    pub cache_version: u32,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
/// Log entry for a single compile, validation, or LLM fix step.
pub struct CompileAttemptLog {
    pub attempt: u32,
    pub phase: String,
    pub duration_ms: u64,
    pub success: bool,
    pub stderr: String,
    pub code_snapshot: String,
}

#[derive(Debug, Clone)]
/// Real-time progress events emitted during WASM codegen, compile, and validation.
pub enum CompileProgressEvent {
    CodeGenerated {
        code: String,
        model: String,
        lines: usize,
    },
    CompileAttempt {
        attempt: u32,
        max_attempts: u32,
        success: bool,
        duration_ms: u64,
        stderr: String,
    },
    ValidationAttempt {
        attempt: u32,
        max_attempts: u32,
        success: bool,
        detail: String,
    },
    LlmFix {
        phase: String,
        attempt: u32,
        code: String,
    },
    /// Human-readable stage update while waiting on a slow external step
    /// (e.g. an LLM request that may hit its per-call timeout).
    Stage { detail: String },
}

#[derive(Debug, Clone)]
/// Detailed output of a successful WASM compilation and validation run.
pub struct CompilationResult {
    pub wasm_bytes: Vec<u8>,
    pub source_code: String,
    pub manifest: LayoutManifest,
    pub attempts: Vec<CompileAttemptLog>,
}

#[derive(Debug, Clone)]
/// Detailed failure preserving the last generated Rust source, compiler/validation
/// diagnostics, and all recorded attempt logs.
pub struct CompilationFailure {
    pub error: String,
    pub last_source_code: String,
    pub last_stderr: String,
    pub attempts: Vec<CompileAttemptLog>,
}

impl std::fmt::Display for CompilationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for CompilationFailure {}

fn emit_progress(
    tx: Option<&tokio::sync::mpsc::UnboundedSender<CompileProgressEvent>>,
    event: CompileProgressEvent,
) {
    if let Some(tx) = tx {
        let _ = tx.send(event);
    }
}

fn record_attempt(
    attempts: &mut Vec<CompileAttemptLog>,
    attempt: u32,
    phase: &str,
    duration_ms: u64,
    success: bool,
    stderr: impl Into<String>,
    code_snapshot: &str,
) {
    attempts.push(CompileAttemptLog {
        attempt,
        phase: phase.to_string(),
        duration_ms,
        success,
        stderr: stderr.into(),
        code_snapshot: code_snapshot.to_string(),
    });
}

fn make_failure(
    error: impl Into<String>,
    last_source_code: String,
    last_stderr: String,
    attempts: Vec<CompileAttemptLog>,
) -> CompilationFailure {
    CompilationFailure {
        error: error.into(),
        last_source_code,
        last_stderr,
        attempts,
    }
}

/// Bumped whenever the embedded guest stdlib or generated-module contract
/// changes. Cached WASM built from an older guest must be recompiled instead of
/// served. v4 changed the multi-page coordinate space and `_confidence` JSON;
/// v5 adds `table_rows_below` with footer/cell-assignment guards; v6 binds
/// `manifest.json` to the exact `.wasm` bytes via `wasm_blake3`; v7 rejects
/// label-like neighbours (trailing colon) as values in `find_label_value`;
/// v8 switches graph transport to binary `OPTG`; v9 tolerates normalized table
/// headers (case/whitespace/parenthetical units/merged prefixes) and keeps
/// every schema column key in emitted table rows.
pub const CACHE_VERSION: u32 = 9;

/// The `optimus-guest` stdlib source, embedded at agent-build time so the
/// generated temp crate is fully self-contained. A `path = "../optimus-guest"`
/// dependency resolves fine in the dev tree but does not exist inside a shipped
/// Tauri bundle, which would make every cache-miss compile fail on user machines.
const GUEST_SRC: &str = include_str!("../../optimus-guest/src/lib.rs");

/// Writes the temp crate's `lib.rs` as a fixed prelude plus the generated user
/// code. The temp crate skeleton (Cargo.toml + embedded guest stdlib) is written
/// once per compile by [`prepare_temp_crate`]; only `lib.rs` changes per attempt.
/// The `#[used]` statics pin alloc/free_buf so rustc emits them as wasm exports
/// even though the generated `extract` never calls them directly.
fn write_guest_lib(src_dir: &std::path::Path, rust_code: &str) -> Result<()> {
    let prelude = r#"mod optimus_guest;
use optimus_guest::*;

#[used]
static __OPTIMUS_KEEP_ALLOC: extern "C" fn(usize) -> *mut u8 = optimus_guest::alloc;
#[used]
static __OPTIMUS_KEEP_FREE_BUF: unsafe extern "C" fn(*mut u8, usize) = optimus_guest::free_buf;
"#;
    fs::write(src_dir.join("lib.rs"), format!("{}{}", prelude, rust_code))?;
    Ok(())
}

/// Materializes the temp crate skeleton before the compile loop.
///
/// Cargo.toml and the embedded guest stdlib are constants for a given compile.
/// They are written unconditionally (not only when missing): a temp crate left
/// behind by a crash/kill — or by an older app version with a stale guest
/// stdlib/manifest — used to poison every later compile for that layout.
/// The per-layout compile locks (in-process mutex + cross-process `.lock` file)
/// plus `TempArtifactGuard` keep concurrent/repeat compiles safe.
fn prepare_temp_crate(temp_crate_dir: &Path, layout_id: &str) -> Result<()> {
    let src_dir = temp_crate_dir.join("src");
    fs::create_dir_all(&src_dir)?;

    let cargo_toml = format!(
        r#"
[package]
name = "{crate_name}"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[profile.release]
# The validation module is tiny; "s" keeps compile latency down and is still
# deterministic (the shipped artifact is this same source recompiled here).
opt-level = "s"
codegen-units = 1

[workspace]
"#,
        crate_name = temp_crate_name(layout_id),
    );
    fs::write(temp_crate_dir.join("Cargo.toml"), cargo_toml)?;
    fs::write(src_dir.join("optimus_guest.rs"), GUEST_SRC)?;
    Ok(())
}

/// True when another (zero-delta) LLM call for `layout_id` would push the
/// per-layout spend over the configured budget. `per_layout` already includes
/// every recorded call, so the delta is intentionally zero.
fn cost_limit_exceeded(tracker: &CostTracker, layout_id: &str, config: &CompilationConfig) -> bool {
    tracker.would_exceed(
        layout_id,
        &TokenUsage::default(),
        config.max_cost_per_layout_cents,
    )
}

#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, fields(layout_id = %layout_id))]
pub async fn compile_extraction_logic(
    layout_id: &str,
    graph: &SpatialGraph,
    schema: &str,
    cache_dir: &Path,
    config: &CompilationConfig,
    provider: Option<&dyn LlmProvider>,
    cost_tracker: &mut CostTracker,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<Vec<u8>> {
    compile_extraction_logic_with_flat_graph(
        layout_id,
        graph,
        None,
        schema,
        cache_dir,
        config,
        provider,
        cost_tracker,
        history,
        event_tx,
    )
    .await
}

/// Like `compile_extraction_logic`, but accepts an optional pre-serialized flat
/// graph (e.g. the one already produced during ingest) so it is not rebuilt.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, fields(layout_id = %layout_id))]
pub async fn compile_extraction_logic_with_flat_graph(
    layout_id: &str,
    graph: &SpatialGraph,
    precomputed_flat_graph: Option<&str>,
    schema: &str,
    cache_dir: &Path,
    config: &CompilationConfig,
    provider: Option<&dyn LlmProvider>,
    cost_tracker: &mut CostTracker,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<Vec<u8>> {
    compile_extraction_logic_detailed(
        layout_id,
        graph,
        precomputed_flat_graph,
        schema,
        cache_dir,
        config,
        provider,
        cost_tracker,
        history,
        event_tx,
        None,
    )
    .await
    .map(|res| res.wasm_bytes)
    .map_err(|f| anyhow!(f.error))
}

/// Compiles and validates the WASM extraction logic, returning full diagnostics
/// (`CompilationResult` with source, manifest, and attempt logs) or
/// `CompilationFailure` preserving the last generated Rust code, stderr, and
/// attempt logs on any error. Optionally streams `CompileProgressEvent` updates.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, fields(layout_id = %layout_id))]
pub async fn compile_extraction_logic_detailed(
    layout_id: &str,
    graph: &SpatialGraph,
    precomputed_flat_graph: Option<&str>,
    schema: &str,
    cache_dir: &Path,
    config: &CompilationConfig,
    provider: Option<&dyn LlmProvider>,
    cost_tracker: &mut CostTracker,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
    progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<CompileProgressEvent>>,
) -> std::result::Result<CompilationResult, CompilationFailure> {
    compile_extraction_logic_detailed_inner(
        layout_id,
        graph,
        precomputed_flat_graph,
        schema,
        cache_dir,
        config,
        provider,
        cost_tracker,
        history,
        event_tx,
        progress_tx,
        true,
    )
    .await
}

/// Like `compile_extraction_logic_detailed`, but checks under the per-layout and
/// cross-process locks whether a sibling just published a valid matching cache
/// entry before running codegen / `cargo build`.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, fields(layout_id = %layout_id))]
pub async fn compile_extraction_logic_if_missing(
    layout_id: &str,
    graph: &SpatialGraph,
    precomputed_flat_graph: Option<&str>,
    schema: &str,
    cache_dir: &Path,
    config: &CompilationConfig,
    provider: Option<&dyn LlmProvider>,
    cost_tracker: &mut CostTracker,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
    progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<CompileProgressEvent>>,
) -> std::result::Result<CompilationResult, CompilationFailure> {
    compile_extraction_logic_detailed_inner(
        layout_id,
        graph,
        precomputed_flat_graph,
        schema,
        cache_dir,
        config,
        provider,
        cost_tracker,
        history,
        event_tx,
        progress_tx,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn compile_extraction_logic_detailed_inner(
    layout_id: &str,
    graph: &SpatialGraph,
    precomputed_flat_graph: Option<&str>,
    schema: &str,
    cache_dir: &Path,
    config: &CompilationConfig,
    provider: Option<&dyn LlmProvider>,
    cost_tracker: &mut CostTracker,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
    progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<CompileProgressEvent>>,
    force_recompile: bool,
) -> std::result::Result<CompilationResult, CompilationFailure> {
    // Validate *before* the per-layout mutex: a non-canonical id must never
    // insert a permanent entry into the process-local lock map. This is also the
    // single layout-id guard for every cache path the compiler writes.
    let lock_path = match compile_lock_path(cache_dir, layout_id) {
        Ok(path) => path,
        Err(e) => {
            return Err(make_failure(
                e.to_string(),
                String::new(),
                String::new(),
                Vec::new(),
            ));
        }
    };
    // Serialize only re-entrant compiles of the *same* layout inside this
    // process. Different layouts use different scratch dirs, but cargo's own
    // exclusive target-dir lock still serializes their build phase.
    let _compile_guard = layout_compile_lock(layout_id).lock_owned().await;
    let mut attempts: Vec<CompileAttemptLog> = Vec::new();
    let mut last_stderr = String::new();

    if let Err(e) = fs::create_dir_all(cache_dir) {
        return Err(make_failure(
            e.to_string(),
            String::new(),
            last_stderr,
            attempts,
        ));
    }
    // Crash litter from atomic publishes (`.tmp*` staging files) accumulates in
    // the cache root; sweep it once per compile. No lock is needed: the
    // `STALE_TEMP_MAX_AGE` age gate protects other layouts' in-flight staging
    // files, and concurrent sweeps only race on `remove_file` errors, which are
    // ignored.
    optimus_core::sweep_stale_temp_files(cache_dir, optimus_core::STALE_TEMP_MAX_AGE);
    // Serializes this layout against other *processes* (CLI vs desktop app) that
    // would otherwise share the layout-keyed scratch crate and artifact paths.
    // Declared before `TempArtifactGuard`, so reverse drop order releases the
    // file lock only after the temp crate/artifacts are cleaned up.
    let _cross_process_guard =
        match acquire_compile_lock_file(&lock_path, COMPILE_LOCK_TIMEOUT).await {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                return Err(make_failure(
                    format!(
                        "timed out waiting for lock {} (another process is compiling layout {})",
                        lock_path.display(),
                        crate::display_id(layout_id)
                    ),
                    String::new(),
                    last_stderr,
                    attempts,
                ));
            }
            Err(e) => {
                return Err(make_failure(
                    format!("failed to lock {}: {}", lock_path.display(), e),
                    String::new(),
                    last_stderr,
                    attempts,
                ));
            }
        };
    // Keep the published extractor available while a replacement is built.
    if !force_recompile {
        if let Ok(wasm_bytes) = fs::read(cache_dir.join(format!("{}.wasm", layout_id))) {
            if let Ok(manifest) = crate::read_bound_manifest(layout_id, cache_dir, &wasm_bytes) {
                if crate::schemas_match(schema, &manifest.schema)
                    && wasmtime::Module::new(shared_engine(), &wasm_bytes)
                        .is_ok_and(|m| m.get_export("extract").is_some())
                {
                    let source_code =
                        fs::read_to_string(cache_dir.join(layout_id).join("source.rs"))
                            .unwrap_or_default();
                    let attempts = load_compile_attempts(layout_id, cache_dir);
                    tracing::info!(
                        "single-flight cache hit after lock for layout {}",
                        crate::display_id(layout_id)
                    );
                    return Ok(CompilationResult {
                        wasm_bytes,
                        source_code,
                        manifest,
                        attempts,
                    });
                }
            }
        }
    }
    let wasm_target_dir = cache_dir.join("wasm_target");
    let flat_graph = match precomputed_flat_graph {
        Some(fg) => fg.to_string(),
        None => crate::serialize_flat_graph(graph),
    };
    let graph_spans: Vec<TextSpan> = graph.nodes.iter().map(|n| n.span.clone()).collect();
    let features = crate::features::DocumentFeatures::compute(&graph_spans);
    let layout_priors = build_layout_priors(&features);
    // When the deterministic detectors found tabular rows, a module that returns
    // no rows is a failure, not a legitimately empty statement.
    let expects_rows = !features.transaction_columns.is_empty()
        || features
            .table_columns
            .as_ref()
            .is_some_and(|cols| cols.len() >= 2);

    let (mut rust_code, init_usage) = codegen::generate_guest_rust_code(
        schema,
        &flat_graph,
        layout_priors.as_deref(),
        provider,
        history,
        event_tx,
    )
    .await
    .map_err(|e| make_failure(e.to_string(), String::new(), String::new(), Vec::new()))?;
    cost_tracker.record(layout_id, &init_usage);

    let model_name = provider
        .map(|p| p.model_name().to_string())
        .unwrap_or_else(|| "offline".into());
    emit_progress(
        progress_tx,
        CompileProgressEvent::CodeGenerated {
            code: rust_code.clone(),
            model: model_name.clone(),
            lines: rust_code.lines().count(),
        },
    );

    let mut compile_attempts = 0u32;
    let mut extraction_attempts = 0u32;
    let mut llm_fix_count = 0u32;
    let mut total_usage = init_usage.clone();

    let rs_path = cache_dir.join(format!("temp_{}.rs", layout_id));
    let temp_crate_dir = cache_dir.join(format!("temp_crate_{}", layout_id));

    let _guard = TempArtifactGuard {
        paths: vec![rs_path.clone()],
        dirs: vec![temp_crate_dir.clone()],
    };

    // The crate skeleton is constant for this compile: write it before the loop
    // (and overwrite any stale crate from a crashed older run). Only `src/lib.rs`
    // is rewritten per attempt inside the loops below.
    if let Err(e) = prepare_temp_crate(&temp_crate_dir, layout_id) {
        return Err(make_failure(
            e.to_string(),
            rust_code,
            last_stderr,
            attempts,
        ));
    }

    // === COMPILE LOOP ===
    tracing::info!(
        "compile pipeline start | layout={} | schema_keys={} | model={} | backoff={}ms",
        crate::display_id(layout_id),
        schema.len(),
        model_name,
        config.retry_backoff_ms,
    );
    let mut backoff_ms = config.retry_backoff_ms;
    let (mut wasm_bytes, mut module) = loop {
        // Guard against *further* spend. `per_layout` already includes every call
        // so far (the initial codegen was recorded above), so pass a zero delta.
        // Previously `total_usage` — the same accumulated total — was passed as
        // the "additional" cost too, double-counting and halving the budget.
        if cost_limit_exceeded(cost_tracker, layout_id, config) {
            tracing::error!("Cost limit exceeded for layout {}", layout_id);
            return Err(make_failure(
                format!("Cost limit exceeded for layout {}", layout_id),
                rust_code,
                last_stderr,
                attempts,
            ));
        }

        let compile_start = Instant::now();
        tracing::info!(
            "cargo build attempt {}/{} for {}",
            compile_attempts + 1,
            config.max_compile_retries,
            crate::display_id(layout_id),
        );
        tracing::debug!("Rust source ({} bytes):\n{}", rust_code.len(), rust_code);

        // A module with no `extract` entry point can never link; skip the cargo
        // invocation (and its latency/backoff) and go straight to the LLM fix.
        let code_is_valid = !rust_code.trim().is_empty() && rust_code.contains("fn extract");
        let mut stderr;
        if code_is_valid {
            if let Err(e) = fs::write(&rs_path, &rust_code) {
                return Err(make_failure(
                    e.to_string(),
                    rust_code,
                    last_stderr,
                    attempts,
                ));
            }

            let output = match compile_wasm_fast_or_cargo(
                layout_id,
                &temp_crate_dir,
                &wasm_target_dir,
                &rust_code,
            )
            .await
            {
                Ok(out) => out,
                Err(e) => {
                    let duration_ms = compile_start.elapsed().as_millis() as u64;
                    let msg = format!("Failed to invoke cargo: {}", e);
                    last_stderr = msg.clone();
                    record_attempt(
                        &mut attempts,
                        compile_attempts + 1,
                        "compile",
                        duration_ms,
                        false,
                        &msg,
                        &rust_code,
                    );
                    emit_progress(
                        progress_tx,
                        CompileProgressEvent::CompileAttempt {
                            attempt: compile_attempts + 1,
                            max_attempts: config.max_compile_retries,
                            success: false,
                            duration_ms,
                            stderr: msg.clone(),
                        },
                    );
                    return Err(make_failure(msg, rust_code, last_stderr, attempts));
                }
            };

            compile_attempts += 1;
            let elapsed = compile_start.elapsed();
            let duration_ms = elapsed.as_millis() as u64;

            let stdout = String::from_utf8_lossy(&output.stdout);
            stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            if !stdout.is_empty() {
                tracing::debug!("cargo stdout ({} bytes):\n{}", stdout.len(), stdout);
            }
            if !stderr.is_empty() && output.status.success() {
                tracing::debug!(
                    "cargo stderr/warnings ({} bytes):\n{}",
                    stderr.len(),
                    stderr
                );
            }

            if output.status.success() {
                let compiled_wasm = wasm_artifact_path(&wasm_target_dir, layout_id);
                match fs::read(&compiled_wasm) {
                    Ok(bytes) => match wasmtime::Module::new(shared_engine(), &bytes) {
                        Ok(module) if module.get_export("extract").is_some() => {
                            tracing::info!(
                                "cargo build OK → attempt {}/{}, {:.2}s, wasm={} bytes",
                                compile_attempts,
                                config.max_compile_retries,
                                elapsed.as_secs_f64(),
                                bytes.len(),
                            );
                            record_attempt(
                                &mut attempts,
                                compile_attempts,
                                "compile",
                                duration_ms,
                                true,
                                &stderr,
                                &rust_code,
                            );
                            emit_progress(
                                progress_tx,
                                CompileProgressEvent::CompileAttempt {
                                    attempt: compile_attempts,
                                    max_attempts: config.max_compile_retries,
                                    success: true,
                                    duration_ms,
                                    stderr,
                                },
                            );
                            break (bytes, module);
                        }
                        Ok(module) => {
                            let exports: Vec<_> = module
                                .exports()
                                .map(|export| export.name().to_owned())
                                .collect();
                            tracing::warn!(
                                "cargo build OK but wasm lacks 'extract' export → attempt {}/{}, exports={:?}",
                                compile_attempts,
                                config.max_compile_retries,
                                exports,
                            );
                            stderr = format!(
                                "the wasm module exports [{}] but has no 'extract' export — the generated code produced an empty/incomplete module",
                                exports.join(", "),
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "cargo build OK but could not inspect wasm exports → attempt {}/{}, error={}",
                                compile_attempts,
                                config.max_compile_retries,
                                e,
                            );
                            stderr = format!("could not inspect wasm exports: {}", e);
                        }
                    },
                    // A successful build whose artifact cannot be read is a real
                    // I/O error — surface it instead of falling through to a
                    // bogus LLM "fix" with warning-only stderr.
                    Err(e) => {
                        tracing::error!(
                            "cargo build succeeded but artifact {:?} could not be read: {}",
                            compiled_wasm,
                            e
                        );
                        stderr = format!("compiled artifact unreadable: {}", e);
                    }
                }
            }
        } else {
            compile_attempts += 1;
            stderr =
                "generated code contains no `extract` function — skipped cargo build".to_string();
        }

        let duration_ms = compile_start.elapsed().as_millis() as u64;
        last_stderr = stderr.clone();
        record_attempt(
            &mut attempts,
            compile_attempts,
            "compile",
            duration_ms,
            false,
            &stderr,
            &rust_code,
        );
        emit_progress(
            progress_tx,
            CompileProgressEvent::CompileAttempt {
                attempt: compile_attempts,
                max_attempts: config.max_compile_retries,
                success: false,
                duration_ms,
                stderr: stderr.clone(),
            },
        );

        tracing::warn!(
            "compile attempt {}/{} failed after {:.2}s\nstderr:\n{}",
            compile_attempts,
            config.max_compile_retries,
            compile_start.elapsed().as_secs_f64(),
            stderr,
        );

        if compile_attempts >= config.max_compile_retries {
            let _ = fs::remove_file(&rs_path);
            tracing::error!("Compilation failed after {} attempts", compile_attempts);
            return Err(make_failure(
                format!(
                    "Compilation failed after {} attempts: {}",
                    compile_attempts, stderr
                ),
                rust_code,
                stderr,
                attempts,
            ));
        }

        if let Some(llm) = provider {
            llm_fix_count += 1;
            tracing::info!(
                "Invoking LLM fix for compilation errors (attempt {})",
                compile_attempts
            );
            let fix_start = Instant::now();
            let fix_prompt = templates::compilation_fix_user(&rust_code, &stderr);
            tracing::debug!("Compilation fix prompt ({} chars)", fix_prompt.len());
            emit_progress(
                progress_tx,
                CompileProgressEvent::Stage {
                    detail: format!(
                        "Compilation failed - asking LLM for repair (attempt {compile_attempts}, timeout {}s).",
                        crate::observability::llm_call_timeout(
                            crate::observability::LlmCallType::CompilationFix
                        )
                        .as_secs()
                    ),
                },
            );
            let (fixed_code, usage) = record_llm_call(
                llm,
                LlmCallType::CompilationFix,
                templates::COMPILATION_FIX_SYSTEM,
                &fix_prompt,
                history,
                event_tx,
            )
            .await
            .map_err(|e| {
                make_failure(
                    e.to_string(),
                    rust_code.clone(),
                    last_stderr.clone(),
                    attempts.clone(),
                )
            })?;
            let fix_duration_ms = fix_start.elapsed().as_millis() as u64;
            tracing::info!(
                "LLM fix returned: {} bytes | cost=${:.4}",
                fixed_code.len(),
                usage.estimated_cost_cents as f64 / 100.0,
            );
            rust_code = codegen::extract_code_block(&fixed_code);
            total_usage.add(&usage);
            cost_tracker.record(layout_id, &usage);
            record_attempt(
                &mut attempts,
                compile_attempts,
                "compile_fix",
                fix_duration_ms,
                true,
                "",
                &rust_code,
            );
            emit_progress(
                progress_tx,
                CompileProgressEvent::LlmFix {
                    phase: "compile".into(),
                    attempt: compile_attempts,
                    code: rust_code.clone(),
                },
            );
        } else {
            let _ = fs::remove_file(&rs_path);
            tracing::error!("Compilation failed and no LLM provider available");
            return Err(make_failure(
                format!("Compilation failed and no LLM provider for fix: {}", stderr),
                rust_code,
                stderr,
                attempts,
            ));
        }

        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        backoff_ms *= 2;
    };

    // === EXTRACTION VALIDATION LOOP ===
    tracing::info!(
        "extraction validation start | layout={} | max_retries={}",
        crate::display_id(layout_id),
        config.max_extraction_retries,
    );
    // A recompiled fix can build successfully yet fail to export `extract`
    // (e.g. the model dropped `#[no_mangle]`). Surface that as the next
    // runtime error instead of executing stale bytes or silently retrying.
    let mut pending_recompile_error: Option<String> = None;
    let validated_plan: Option<crate::ir::ExtractionPlan>;
    loop {
        // Extraction fixes are LLM calls too. Without this guard the loop could
        // spend unbounded money before its retry counter tripped; only the
        // compile loop used to check the budget.
        if cost_limit_exceeded(cost_tracker, layout_id, config) {
            tracing::error!(
                "Cost limit exceeded for layout {} during extraction validation",
                layout_id
            );
            return Err(make_failure(
                format!("Cost limit exceeded for layout {}", layout_id),
                rust_code,
                last_stderr,
                attempts,
            ));
        }

        extraction_attempts += 1;
        let val_start = Instant::now();

        let exec_error: Option<String>;
        let recompile_error = pending_recompile_error.take();
        let output_json = if let Some(err) = &recompile_error {
            tracing::warn!(
                "fix recompile produced no usable module for {}: {}",
                crate::display_id(layout_id),
                err
            );
            exec_error = Some(err.clone());
            String::new()
        } else {
            match run_wasm_module(&module, &flat_graph) {
                Ok(json) => {
                    exec_error = None;
                    json
                }
                Err(e) => {
                    let msg = e.to_string();
                    exec_error = Some(msg.clone());
                    last_stderr = msg.clone();
                    tracing::warn!(
                        "WASM execution failed for {} (attempt {}/{}): {}",
                        crate::display_id(layout_id),
                        extraction_attempts,
                        config.max_extraction_retries,
                        msg,
                    );
                    if extraction_attempts >= config.max_extraction_retries {
                        let duration_ms = val_start.elapsed().as_millis() as u64;
                        record_attempt(
                            &mut attempts,
                            extraction_attempts,
                            "validation",
                            duration_ms,
                            false,
                            &msg,
                            &rust_code,
                        );
                        emit_progress(
                            progress_tx,
                            CompileProgressEvent::ValidationAttempt {
                                attempt: extraction_attempts,
                                max_attempts: config.max_extraction_retries,
                                success: false,
                                detail: msg.clone(),
                            },
                        );
                        let _ = fs::remove_file(&rs_path);
                        return Err(make_failure(
                            format!(
                                "WASM execution failed after {} extraction attempts: {}",
                                extraction_attempts, msg
                            ),
                            rust_code,
                            msg,
                            attempts,
                        ));
                    }
                    String::new()
                }
            }
        };

        let schema_fields = match codegen::parse_schema_fields(schema) {
            Ok(fields) => fields,
            Err(e) => {
                return Err(make_failure(
                    e.to_string(),
                    rust_code,
                    last_stderr,
                    attempts,
                ));
            }
        };
        let mut val_detail: Option<String> = None;
        if !output_json.is_empty() {
            let parsed: Result<serde_json::Value, _> = serde_json::from_str(&output_json);
            if let Ok(ref val) = parsed {
                if schema_matches(val, &schema_fields)
                    && !extraction_is_empty(val, &schema_fields, expects_rows)
                {
                    // Tier-1 eligibility: a declarative plan may only be
                    // published when it exactly reproduces the WASM output on
                    // both the onboarding sample and the counterfactual-mutated
                    // graph. Otherwise extraction stays on WASM.
                    let candidate_plan = crate::ir::try_compile_plan(schema)
                        .filter(|plan| plan.parity_matches(graph, val));
                    match validate_perturbation(
                        &module,
                        &flat_graph,
                        graph,
                        val,
                        &schema_fields,
                        expects_rows,
                        candidate_plan.as_ref(),
                    ) {
                        Err(perturb_err) => {
                            tracing::warn!(
                                "Perturbation validation rejected candidate: {}",
                                perturb_err
                            );
                            val_detail = Some(perturb_err);
                        }
                        Ok(plan_verified) => {
                            validated_plan =
                                candidate_plan.filter(|_| plan_verified).map(|mut plan| {
                                    plan.bind_to_wasm(&wasm_bytes);
                                    plan
                                });
                            if validated_plan.is_some() {
                                tracing::debug!(
                                    "Tier-1 ExtractionPlan verified for {}",
                                    crate::display_id(layout_id)
                                );
                            }
                            let duration_ms = val_start.elapsed().as_millis() as u64;
                            record_attempt(
                                &mut attempts,
                                extraction_attempts,
                                "validation",
                                duration_ms,
                                true,
                                "",
                                &rust_code,
                            );
                            emit_progress(
                                progress_tx,
                                CompileProgressEvent::ValidationAttempt {
                                    attempt: extraction_attempts,
                                    max_attempts: config.max_extraction_retries,
                                    success: true,
                                    detail: format!("{} fields matched", schema_fields.len()),
                                },
                            );
                            tracing::info!(
                                "extraction OK → {} fields matched after {} validation attempts",
                                schema_fields.len(),
                                extraction_attempts,
                            );
                            break;
                        }
                    }
                } else {
                    let missing: Vec<String> = schema_fields
                        .iter()
                        .filter(|f| !field_matches(val, f))
                        .map(|f| f.name.clone())
                        .collect();
                    let is_empty = extraction_is_empty(val, &schema_fields, expects_rows);
                    let detail = format!(
                        "missing fields: {:?}, empty={}, got: {}",
                        missing,
                        is_empty,
                        truncate_chars(&output_json, 200),
                    );
                    tracing::debug!("Extraction validation: {}", detail);
                    val_detail = Some(detail);
                }
            } else if let Err(ref e) = parsed {
                val_detail = Some(format!(
                    "invalid JSON output ({}): {}",
                    e,
                    truncate_chars(&output_json, 200)
                ));
            }
        }

        let failure_detail = exec_error
            .clone()
            .or(val_detail)
            .unwrap_or_else(|| "no output".to_string());
        last_stderr = failure_detail.clone();
        let val_duration_ms = val_start.elapsed().as_millis() as u64;
        record_attempt(
            &mut attempts,
            extraction_attempts,
            "validation",
            val_duration_ms,
            false,
            &failure_detail,
            &rust_code,
        );
        emit_progress(
            progress_tx,
            CompileProgressEvent::ValidationAttempt {
                attempt: extraction_attempts,
                max_attempts: config.max_extraction_retries,
                success: false,
                detail: failure_detail,
            },
        );

        // A fix is warranted when the module either crashed at runtime or
        // produced JSON that doesn't match the schema. Runtime crashes get the
        // actual wasm error so the LLM can repair the code instead of us
        // silently recompiling identical bytes.
        let fix_prompt = if let Some(err) = &recompile_error {
            templates::compilation_fix_user(&rust_code, err)
        } else if let Some(err) = &exec_error {
            templates::extraction_runtime_fix_user(&rust_code, schema, err)
        } else if output_json.is_empty() {
            templates::extraction_runtime_fix_user(
                &rust_code,
                schema,
                "guest returned empty output",
            )
        } else {
            templates::extraction_fix_user(&rust_code, schema, &output_json)
        };

        if extraction_attempts >= config.max_extraction_retries {
            let _ = fs::remove_file(&rs_path);
            let got = if output_json.is_empty() {
                exec_error.as_deref().unwrap_or("no output").to_string()
            } else {
                truncate_chars(&output_json, 200).to_string()
            };
            return Err(make_failure(
                format!(
                    "Extraction validation failed after {} attempts: expected schema {} got {}",
                    extraction_attempts, schema, got
                ),
                rust_code,
                last_stderr,
                attempts,
            ));
        }

        if let Some(llm) = provider {
            llm_fix_count += 1;
            tracing::info!(
                "Invoking LLM fix for extraction (attempt {})",
                extraction_attempts,
            );
            tracing::debug!("Extraction fix prompt ({} chars)", fix_prompt.len());
            let fix_start = Instant::now();
            let (call_type, system, phase, attempt_phase) = if recompile_error.is_some() {
                (
                    LlmCallType::CompilationFix,
                    templates::COMPILATION_FIX_SYSTEM,
                    "compile",
                    "compile_fix",
                )
            } else {
                (
                    LlmCallType::ExtractionFix,
                    templates::EXTRACTION_FIX_SYSTEM,
                    "extraction",
                    "extraction_fix",
                )
            };
            emit_progress(
                progress_tx,
                CompileProgressEvent::Stage {
                    detail: format!(
                        "Validation failed - asking LLM for {phase} repair (attempt {extraction_attempts}, timeout {}s).",
                        crate::observability::llm_call_timeout(call_type).as_secs()
                    ),
                },
            );
            let (fixed_code, usage) =
                record_llm_call(llm, call_type, system, &fix_prompt, history, event_tx)
                    .await
                    .map_err(|e| {
                        make_failure(
                            e.to_string(),
                            rust_code.clone(),
                            last_stderr.clone(),
                            attempts.clone(),
                        )
                    })?;
            let fix_duration_ms = fix_start.elapsed().as_millis() as u64;
            tracing::info!(
                "LLM fix returned: {} bytes | cost=${:.4}",
                fixed_code.len(),
                usage.estimated_cost_cents as f64 / 100.0,
            );
            rust_code = codegen::extract_code_block(&fixed_code);
            total_usage.add(&usage);
            cost_tracker.record(layout_id, &usage);
            record_attempt(
                &mut attempts,
                extraction_attempts,
                attempt_phase,
                fix_duration_ms,
                true,
                "",
                &rust_code,
            );
            emit_progress(
                progress_tx,
                CompileProgressEvent::LlmFix {
                    phase: phase.into(),
                    attempt: extraction_attempts,
                    code: rust_code.clone(),
                },
            );
        } else {
            let got = if output_json.is_empty() {
                exec_error.as_deref().unwrap_or("no output").to_string()
            } else {
                truncate_chars(&output_json, 200).to_string()
            };
            tracing::error!("Extraction validation failed and no LLM provider available");
            return Err(make_failure(
                format!(
                    "Extraction validation failed after {} attempts and no LLM provider for fix: expected schema {} got {}",
                    extraction_attempts, schema, got
                ),
                rust_code,
                last_stderr,
                attempts,
            ));
        }

        // Recompile with fixed code
        tracing::info!(
            "recompiling after extraction fix (attempt {}/{})",
            extraction_attempts,
            config.max_extraction_retries,
        );
        let recompile_start = Instant::now();
        if let Err(e) = fs::write(&rs_path, &rust_code) {
            return Err(make_failure(
                e.to_string(),
                rust_code,
                last_stderr,
                attempts,
            ));
        }
        let temp_crate_dir = cache_dir.join(format!("temp_crate_{}", layout_id));
        let output = match compile_wasm_fast_or_cargo(
            layout_id,
            &temp_crate_dir,
            &wasm_target_dir,
            &rust_code,
        )
        .await
        {
            Ok(out) => out,
            Err(e) => {
                let rec_duration_ms = recompile_start.elapsed().as_millis() as u64;
                let msg = format!("Failed to invoke cargo for fix: {}", e);
                last_stderr = msg.clone();
                record_attempt(
                    &mut attempts,
                    extraction_attempts,
                    "recompile",
                    rec_duration_ms,
                    false,
                    &msg,
                    &rust_code,
                );
                emit_progress(
                    progress_tx,
                    CompileProgressEvent::CompileAttempt {
                        attempt: extraction_attempts,
                        max_attempts: config.max_compile_retries,
                        success: false,
                        duration_ms: rec_duration_ms,
                        stderr: msg.clone(),
                    },
                );
                return Err(make_failure(msg, rust_code, last_stderr, attempts));
            }
        };

        let rec_stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let rec_elapsed = recompile_start.elapsed();
        let rec_duration_ms = rec_elapsed.as_millis() as u64;

        if !output.status.success() {
            last_stderr = rec_stderr.clone();
            record_attempt(
                &mut attempts,
                extraction_attempts,
                "recompile",
                rec_duration_ms,
                false,
                &rec_stderr,
                &rust_code,
            );
            emit_progress(
                progress_tx,
                CompileProgressEvent::CompileAttempt {
                    attempt: extraction_attempts,
                    max_attempts: config.max_compile_retries,
                    success: false,
                    duration_ms: rec_duration_ms,
                    stderr: rec_stderr.clone(),
                },
            );
            tracing::warn!(
                "Recompilation for fix FAILED ({:.2}s)\n{}",
                rec_elapsed.as_secs_f64(),
                rec_stderr,
            );
            // The loop head already counts this attempt; do not double-count.
            if extraction_attempts >= config.max_extraction_retries {
                let _ = fs::remove_file(&rs_path);
                return Err(make_failure(
                    format!("Recompilation for fix failed: {}", rec_stderr),
                    rust_code,
                    rec_stderr,
                    attempts,
                ));
            }
            pending_recompile_error = Some(rec_stderr);
            continue;
        }

        tracing::info!("recompile OK → {:.2}s", rec_elapsed.as_secs_f64());

        let compiled_wasm = wasm_artifact_path(&wasm_target_dir, layout_id);
        let bytes = match fs::read(&compiled_wasm) {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::error!("Could not read recompiled WASM {:?}: {}", compiled_wasm, e);
                let msg = format!("Could not read recompiled WASM: {}", e);
                last_stderr = msg.clone();
                record_attempt(
                    &mut attempts,
                    extraction_attempts,
                    "recompile",
                    rec_duration_ms,
                    false,
                    &msg,
                    &rust_code,
                );
                return Err(make_failure(msg, rust_code, last_stderr, attempts));
            }
        };
        match wasmtime::Module::new(shared_engine(), &bytes) {
            Ok(recompiled) if recompiled.get_export("extract").is_some() => {
                record_attempt(
                    &mut attempts,
                    extraction_attempts,
                    "recompile",
                    rec_duration_ms,
                    true,
                    &rec_stderr,
                    &rust_code,
                );
                emit_progress(
                    progress_tx,
                    CompileProgressEvent::CompileAttempt {
                        attempt: extraction_attempts,
                        max_attempts: config.max_compile_retries,
                        success: true,
                        duration_ms: rec_duration_ms,
                        stderr: rec_stderr,
                    },
                );
                (wasm_bytes, module) = (bytes, recompiled);
            }
            Ok(recompiled) => {
                let exports: Vec<_> = recompiled
                    .exports()
                    .map(|export| export.name().to_owned())
                    .collect();
                // Keep the previous module in `wasm_bytes`; the next loop
                // iteration feeds this error to the LLM instead of executing a
                // module that can never be called.
                let err_msg = format!(
                    "recompiled module exports [{}] but has no 'extract' export",
                    exports.join(", ")
                );
                last_stderr = err_msg.clone();
                record_attempt(
                    &mut attempts,
                    extraction_attempts,
                    "recompile",
                    rec_duration_ms,
                    false,
                    &err_msg,
                    &rust_code,
                );
                emit_progress(
                    progress_tx,
                    CompileProgressEvent::CompileAttempt {
                        attempt: extraction_attempts,
                        max_attempts: config.max_compile_retries,
                        success: false,
                        duration_ms: rec_duration_ms,
                        stderr: err_msg.clone(),
                    },
                );
                pending_recompile_error = Some(err_msg);
                continue;
            }
            Err(e) => {
                let err_msg = format!("could not inspect recompiled wasm exports: {}", e);
                last_stderr = err_msg.clone();
                record_attempt(
                    &mut attempts,
                    extraction_attempts,
                    "recompile",
                    rec_duration_ms,
                    false,
                    &err_msg,
                    &rust_code,
                );
                emit_progress(
                    progress_tx,
                    CompileProgressEvent::CompileAttempt {
                        attempt: extraction_attempts,
                        max_attempts: config.max_compile_retries,
                        success: false,
                        duration_ms: rec_duration_ms,
                        stderr: err_msg.clone(),
                    },
                );
                pending_recompile_error = Some(err_msg);
                continue;
            }
        }
    }

    let artifact_dir = cache_dir.join(layout_id);
    let manifest = LayoutManifest {
        layout_id: layout_id.to_string(),
        schema: schema.to_string(),
        flat_graph,
        model: model_name.clone(),
        compile_attempts,
        extraction_attempts,
        llm_fix_count,
        token_usage: total_usage.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        cache_version: CACHE_VERSION,
    };
    let publish = (|| -> Result<()> {
        let json = manifest_json(&manifest, &wasm_bytes)
            .ok_or_else(|| anyhow!("could not serialize layout manifest"))?;
        fs::create_dir_all(&artifact_dir)?;
        let wasm_path = cache_dir.join(format!("{layout_id}.wasm"));
        persist_bytes_atomically(cache_dir, &wasm_path, &wasm_bytes)?;
        let manifest_path = artifact_dir.join("manifest.json");
        // Readers verify that this manifest is bound to the executable bytes.
        persist_bytes_atomically(&artifact_dir, &manifest_path, json.as_bytes())?;

        // Also store schema-keyed variant artifacts so multiple approved schemas
        // on the same layout coexist without clobbering each other.
        let schema_hash = normalized_schema_hash(schema);
        let variants_dir = artifact_dir.join("variants");
        fs::create_dir_all(&variants_dir)?;
        let variant_wasm = variants_dir.join(format!("{schema_hash}.wasm"));
        persist_bytes_atomically(&variants_dir, &variant_wasm, &wasm_bytes)?;
        let variant_manifest = variants_dir.join(format!("{schema_hash}.manifest.json"));
        persist_bytes_atomically(&variants_dir, &variant_manifest, json.as_bytes())?;

        if let Some(plan) = validated_plan.as_ref() {
            if let Err(e) = crate::ir::persist_plan(layout_id, cache_dir, plan) {
                tracing::warn!("Failed to persist ExtractionPlan for {layout_id}: {e}");
            }
            if let Err(e) = crate::ir::persist_variant_plan(layout_id, cache_dir, plan) {
                tracing::warn!("Failed to persist variant ExtractionPlan for {layout_id}: {e}");
            }
        } else {
            crate::ir::remove_plans(layout_id, cache_dir, schema);
        }
        Ok(())
    })();
    if let Err(error) = publish {
        return Err(make_failure(
            format!("could not publish layout {layout_id}: {error}"),
            rust_code,
            last_stderr,
            attempts,
        ));
    }

    let source_path = artifact_dir.join("source.rs");
    if let Err(error) = persist_bytes_atomically(&artifact_dir, &source_path, rust_code.as_bytes())
    {
        tracing::warn!("Failed to write source.rs to {source_path:?}: {error}");
    }
    persist_compile_attempts(&artifact_dir, &attempts);

    tracing::info!(
        "compile pipeline DONE | layout={} | model={} | compile_attempts={} | extraction_attempts={} | wasm={} bytes | total_cost=${:.4}",
        crate::display_id(layout_id),
        model_name,
        compile_attempts,
        extraction_attempts,
        wasm_bytes.len(),
        total_usage.estimated_cost_cents as f64 / 100.0,
    );

    Ok(CompilationResult {
        wasm_bytes,
        source_code: rust_code,
        manifest,
        attempts,
    })
}

/// Atomically publishes `bytes` at `dest`. The bytes are staged in a temp file
/// inside `stage_dir` (same directory/volume, so `persist` is a rename) and
/// flushed with `sync_all` first, so an interrupted compile can never leave a
/// truncated artifact that a reader would happily load and fail on.
///
/// The staging file comes from [`optimus_core::staging_tempfile`] (umask-honoring
/// mode on Unix) and its `.tmp*` litter is swept by
/// [`optimus_core::sweep_stale_temp_files`], matching the router's
/// `LayoutDb::store`.
fn persist_bytes_atomically(stage_dir: &Path, dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    fs::create_dir_all(stage_dir)?;
    let mut tmp = optimus_core::staging_tempfile(stage_dir)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    // Same Windows replace race as `optimus_router::LayoutDb::store`: concurrent
    // compiles of one layout must not fail on a transient ERROR_ACCESS_DENIED.
    let mut delay = std::time::Duration::from_millis(2);
    for _ in 0..5 {
        match tmp.persist(dest) {
            Ok(_) => return Ok(()),
            Err(e) if e.error.kind() == std::io::ErrorKind::PermissionDenied => {
                tmp = e.file;
                std::thread::sleep(delay);
                delay *= 2;
            }
            Err(e) => return Err(e.error),
        }
    }
    tmp.persist(dest).map(|_| ()).map_err(|e| e.error)
}

/// Serializes `manifest` and binds it to the exact WASM bytes it describes.
///
/// `wasm_blake3` is inserted into the JSON only, never into [`LayoutManifest`]
/// itself: the struct is built by other crates and must keep its shape, while
/// serde ignores the extra key when deserializing the manifest back. Consumers
/// use the hash to reject a manifest that outlived the `.wasm` it was written
/// for (e.g. a failed recompile left the old pair in place).
///
/// The key must stay absent from `LayoutManifest`: a struct field of the same
/// name would be silently overwritten by the insert below (the round-trip test
/// pins that the struct does not own it).
fn manifest_json(manifest: &LayoutManifest, wasm_bytes: &[u8]) -> Option<String> {
    let mut value = serde_json::to_value(manifest).ok()?;
    // `as_object_mut` instead of `value["…"] =`: indexing panics if the manifest
    // ever serializes to a non-object, whereas `?` returns `None` and the caller
    // logs a warning.
    let obj = value.as_object_mut()?;
    obj.insert(
        "wasm_blake3".into(),
        serde_json::json!(blake3::hash(wasm_bytes).to_hex().to_string()),
    );
    serde_json::to_string_pretty(&value).ok()
}

pub fn normalized_schema_hash(schema: &str) -> String {
    let canonical = serde_json::from_str::<serde_json::Value>(schema)
        .ok()
        .and_then(|v| serde_json::to_string(&v).ok())
        .unwrap_or_else(|| schema.trim().to_string());
    blake3::hash(canonical.as_bytes()).to_hex().to_string()
}

fn collect_extracted_leaf_values(
    val: &serde_json::Value,
    fields: &[codegen::SchemaField],
    prefix: &str,
    out: &mut Vec<(String, String)>,
) {
    for f in fields {
        let path = if prefix.is_empty() {
            f.name.clone()
        } else {
            format!("{prefix}.{}", f.name)
        };
        match f.field_type.as_str() {
            "array" => {}
            "object" => {
                if let Some(child) = val.get(&f.name) {
                    collect_extracted_leaf_values(child, &f.children, &path, out);
                }
            }
            _ => {
                if let Some(s) = val.get(&f.name).and_then(|v| v.as_str()) {
                    let t = s.trim();
                    if t.len() >= 2 && !t.eq_ignore_ascii_case("unknown") {
                        out.push((path, t.to_string()));
                    }
                }
            }
        }
    }
}

fn perturb_value_like(orig: &str, idx: usize) -> String {
    let t = orig.trim();
    if t.starts_with('$')
        && t[1..]
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == ',')
    {
        return format!("${}.99", 9100 + idx);
    }
    if t.len() == 10 && t.as_bytes()[4] == b'-' && t.as_bytes()[7] == b'-' {
        return format!("209{}-12-{:02}", idx % 9, 10 + (idx % 18));
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        return format!("{}", 9100 + idx);
    }
    format!("OPT_PERTURB_{idx}")
}

fn perturb_flat_graph(flat_graph: &str, substitutions: &[(String, String)]) -> (String, usize) {
    let mut replaced = 0usize;
    let mut out = String::with_capacity(flat_graph.len() + 64);
    for line in flat_graph.lines() {
        let parts: Vec<&str> = line.splitn(9, '|').collect();
        if parts.len() < 5 {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let mut rebuilt: Vec<String> = parts.iter().map(|p| (*p).to_string()).collect();
        for field in rebuilt.iter_mut().take(5) {
            let trimmed = field.trim();
            if trimmed == "None" || trimmed.is_empty() {
                continue;
            }
            // Do not mutate pure `Label:` tokens themselves.
            if trimmed.ends_with(':') {
                continue;
            }
            let mut replacement: Option<String> = None;
            for (orig, rep) in substitutions {
                if trimmed == orig {
                    replacement = Some(rep.clone());
                    break;
                }
            }
            if replacement.is_none() {
                if let Some(colon) = trimmed.find(':') {
                    let label_part = &trimmed[..=colon];
                    let val_part = trimmed[colon + 1..].trim();
                    for (orig, rep) in substitutions {
                        if val_part == orig {
                            replacement = Some(format!("{label_part} {rep}"));
                            break;
                        }
                    }
                }
            }
            if let Some(rep) = replacement {
                *field = rep;
                replaced += 1;
            }
        }
        out.push_str(&rebuilt.join("|"));
        out.push('\n');
    }
    (out, replaced)
}

fn lookup_nested_str<'a>(val: &'a serde_json::Value, path: &str) -> Option<&'a str> {
    let mut cur = val;
    for seg in path.split('.') {
        cur = cur.get(seg)?;
    }
    cur.as_str()
}

fn substitute_span_text(text: &str, substitutions: &[(String, String)]) -> Option<String> {
    let trimmed = text.trim();
    if trimmed == "None" || trimmed.is_empty() || trimmed.ends_with(':') {
        return None;
    }
    for (orig, rep) in substitutions {
        if trimmed == orig {
            return Some(rep.clone());
        }
    }
    if let Some(colon) = trimmed.find(':') {
        let label_part = &trimmed[..=colon];
        let val_part = trimmed[colon + 1..].trim();
        for (orig, rep) in substitutions {
            if val_part == orig {
                return Some(format!("{label_part} {rep}"));
            }
        }
    }
    None
}

fn perturb_spatial_graph(
    graph: &optimus_core::SpatialGraph,
    substitutions: &[(String, String)],
) -> optimus_core::SpatialGraph {
    let mut twin = graph.clone();
    for node in &mut twin.nodes {
        if let Some(replacement) = substitute_span_text(&node.span.text, substitutions) {
            node.span.text = replacement;
        }
    }
    twin
}

/// Counterfactual validation oracle: mutates sample scalar values in a twin
/// flat graph and re-runs the compiled WASM module to reject hardcoded literals.
/// Also checks optional Tier-1 [`ExtractionPlan`] exact parity on the mutated
/// graph; the returned bool is true only when the plan matches every value.
#[allow(clippy::too_many_arguments)]
fn validate_perturbation(
    module: &wasmtime::Module,
    flat_graph: &str,
    graph: &optimus_core::SpatialGraph,
    sample_val: &serde_json::Value,
    fields: &[codegen::SchemaField],
    expects_rows: bool,
    plan: Option<&crate::ir::ExtractionPlan>,
) -> std::result::Result<bool, String> {
    let mut leaf_values = Vec::new();
    collect_extracted_leaf_values(sample_val, fields, "", &mut leaf_values);
    if leaf_values.is_empty() {
        return Ok(false);
    }
    let substitutions: Vec<(String, String)> = leaf_values
        .iter()
        .enumerate()
        .map(|(i, (_, orig))| (orig.clone(), perturb_value_like(orig, i)))
        .collect();
    let (perturbed_graph, hits) = perturb_flat_graph(flat_graph, &substitutions);
    if hits == 0 {
        return Ok(false);
    }

    let perturbed_out = run_wasm_module(module, &perturbed_graph)
        .map_err(|e| format!("Perturbation validation runtime failure: {e}"))?;
    let perturbed_val: serde_json::Value = serde_json::from_str(&perturbed_out)
        .map_err(|e| format!("Perturbation validation produced invalid JSON: {e}"))?;

    if !schema_matches(&perturbed_val, fields)
        || extraction_is_empty(&perturbed_val, fields, expects_rows)
    {
        return Err(
            "Perturbation validation failed: extractor did not generalize to mutated values"
                .to_string(),
        );
    }

    for ((field_path, orig), (_, rep)) in leaf_values.iter().zip(substitutions.iter()) {
        if let Some(got) = lookup_nested_str(&perturbed_val, field_path) {
            if got.trim() == orig {
                return Err(format!(
                    "Perturbation validation failed: extractor hardcoded sample value `{orig}` for `{field_path}` after document value changed to `{rep}`; resolve dynamically from graph"
                ));
            }
        }
    }
    let plan_parity = match plan {
        Some(plan) => {
            let perturbed_spatial = perturb_spatial_graph(graph, &substitutions);
            plan.parity_matches(&perturbed_spatial, &perturbed_val)
        }
        None => false,
    };
    Ok(plan_parity)
}

fn persist_compile_attempts(artifact_dir: &Path, attempts: &[CompileAttemptLog]) {
    if let Ok(json) = serde_json::to_string_pretty(attempts) {
        // Atomic so a torn write cannot silently parse as "no attempts" and blank
        // the Compiler Log for a layout that did compile.
        let path = artifact_dir.join("compile_attempts.json");
        if let Err(e) = persist_bytes_atomically(artifact_dir, &path, json.as_bytes()) {
            tracing::warn!("Failed to write compile_attempts.json to {:?}: {}", path, e);
        }
    }
}

/// Loads persisted compile/validation attempt logs for `layout_id` from
/// `{cache_dir}/{layout_id}/compile_attempts.json`. Returns an empty vector if
/// `layout_id` is not canonical or if the file is missing or malformed.
#[tracing::instrument(level = "debug", skip_all, fields(layout_id = %layout_id))]
pub fn load_compile_attempts(layout_id: &str, cache_dir: &Path) -> Vec<CompileAttemptLog> {
    if !is_canonical_layout_id(layout_id) {
        return Vec::new();
    }
    let path = cache_dir.join(layout_id).join("compile_attempts.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Checks that the output exposes exactly the requested keys, plus optional confidence.
fn schema_matches(val: &serde_json::Value, fields: &[codegen::SchemaField]) -> bool {
    val.as_object().is_some_and(|object| {
        fields.is_empty()
            || (object.len() - usize::from(object.contains_key("_confidence")) == fields.len()
                && fields.iter().all(|f| field_matches(val, f)))
    })
}

/// True when every scalar field came back as the guest's "Unknown"/empty
/// placeholder — the module compiled and ran but extracted nothing meaningful.
/// Without this, an all-"Unknown" result passed `schema_matches` (which only
/// checks presence) and got cached as a "successful" extractor.
///
/// Array fields are ignored: a statement may legitimately have zero rows. An
/// all-array or empty schema is likewise accepted (nothing to be empty about).
fn collect_scalar_leaves<'a>(
    val: &'a serde_json::Value,
    fields: &'a [codegen::SchemaField],
    any_present: &mut bool,
    all_unknown: &mut bool,
) {
    for f in fields {
        match f.field_type.as_str() {
            "array" => {}
            "object" => {
                if let Some(child_val) = val.get(&f.name) {
                    collect_scalar_leaves(child_val, &f.children, any_present, all_unknown);
                }
            }
            _ => {
                *any_present = true;
                let unknown = match val.get(&f.name) {
                    Some(serde_json::Value::String(s)) => {
                        let t = s.trim();
                        t.is_empty() || t.eq_ignore_ascii_case("unknown")
                    }
                    Some(serde_json::Value::Null) | None => true,
                    Some(_) => false,
                };
                if !unknown {
                    *all_unknown = false;
                }
            }
        }
    }
}

fn collect_array_fields<'a>(
    val: &'a serde_json::Value,
    fields: &'a [codegen::SchemaField],
    any_array: &mut bool,
    any_non_empty: &mut bool,
) {
    for f in fields {
        match f.field_type.as_str() {
            "array" => {
                *any_array = true;
                if matches!(
                    val.get(&f.name),
                    Some(serde_json::Value::Array(items)) if !items.is_empty()
                ) {
                    *any_non_empty = true;
                }
            }
            "object" => {
                if let Some(child_val) = val.get(&f.name) {
                    collect_array_fields(child_val, &f.children, any_array, any_non_empty);
                }
            }
            _ => {}
        }
    }
}

fn extraction_is_empty(
    val: &serde_json::Value,
    fields: &[codegen::SchemaField],
    expects_rows: bool,
) -> bool {
    if expects_rows {
        let mut any_array = false;
        let mut any_non_empty = false;
        collect_array_fields(val, fields, &mut any_array, &mut any_non_empty);
        if any_array {
            return !any_non_empty;
        }
    }

    let mut any_scalar = false;
    let mut all_unknown = true;
    collect_scalar_leaves(val, fields, &mut any_scalar, &mut all_unknown);
    any_scalar && all_unknown
}

fn field_matches(val: &serde_json::Value, f: &codegen::SchemaField) -> bool {
    let v = val.get(&f.name);
    match f.field_type.as_str() {
        "array" => match v {
            // Empty arrays are valid (a statement may legitimately have zero rows).
            Some(serde_json::Value::Array(items)) => items.iter().all(|it| {
                it.as_object()
                    .map(|o| {
                        f.columns.is_empty()
                            || (o.len() == f.columns.len()
                                && f.columns.iter().all(|(_, key)| o.contains_key(key)))
                    })
                    .unwrap_or(false)
            }),
            _ => false,
        },
        "object" => match v {
            Some(child @ serde_json::Value::Object(_)) => {
                f.children.iter().all(|c| field_matches(child, c))
            }
            _ => false,
        },
        _ => v.is_some(),
    }
}

/// Shared wasmtime engine used for compile-time validation. Engine creation
/// compiles the Cranelift ISA, so building one per validation attempt (and
/// another per export check) was significant overhead.
fn shared_engine() -> &'static wasmtime::Engine {
    static ENGINE: OnceLock<wasmtime::Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut config = wasmtime::Config::new();
        config.cranelift_opt_level(wasmtime::OptLevel::Speed);
        config.consume_fuel(true);
        config.memory_reservation(100 * 1024 * 1024);
        wasmtime::Engine::new(&config).expect("failed to build wasmtime engine")
    })
}

#[cfg(test)]
fn wasm_exports(wasm_bytes: &[u8]) -> Result<Vec<String>> {
    let module = wasmtime::Module::new(shared_engine(), wasm_bytes)?;
    Ok(module.exports().map(|e| e.name().to_string()).collect())
}

fn run_wasm_module(module: &wasmtime::Module, flat_graph: &str) -> Result<String> {
    let engine = shared_engine();
    let limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(100 * 1024 * 1024)
        .build();
    let mut store = wasmtime::Store::new(engine, limits);
    store.limiter(|limits| limits);
    store.set_fuel(1_000_000_000u64)?;
    let linker = wasmtime::Linker::new(engine);
    let instance = linker.instantiate(&mut store, module)?;

    let memory = instance
        .get_memory(&mut store, "memory")
        .ok_or_else(|| anyhow!("No memory export"))?;
    let alloc_fn = instance.get_typed_func::<u32, u32>(&mut store, "alloc")?;
    let extract_fn = instance.get_typed_func::<(u32, u32), u32>(&mut store, "extract")?;
    let free_fn = instance.get_typed_func::<(u32, u32), ()>(&mut store, "free_buf")?;

    let graph_bytes = flat_graph.as_bytes();
    let graph_len = u32::try_from(graph_bytes.len()).map_err(|_| {
        anyhow!(
            "flat graph is {} bytes, which exceeds the wasm u32 address limit",
            graph_bytes.len()
        )
    })?;
    let guest_ptr = alloc_fn.call(&mut store, graph_len)?;
    memory.write(&mut store, guest_ptr as usize, graph_bytes)?;

    let result_ptr = extract_fn.call(&mut store, (guest_ptr, graph_len))?;
    if result_ptr == 0 {
        let _ = free_fn.call(&mut store, (guest_ptr, graph_len));
        return Err(anyhow!("extract returned null"));
    }

    let mut len_buf = [0u8; 4];
    memory.read(&store, result_ptr as usize, &mut len_buf)?;
    let result_len = u32::from_le_bytes(len_buf);

    if result_len > 10 * 1024 * 1024 {
        let _ = free_fn.call(&mut store, (guest_ptr, graph_len));
        return Err(anyhow!(
            "WASM result length {} exceeds 10MB limit",
            result_len
        ));
    }

    // `result_ptr` is guest-controlled; `result_ptr + 4` can overflow u32 for a
    // crafted/corrupted module (panic in debug, wrap in release).
    let data_start = (result_ptr as usize)
        .checked_add(4)
        .ok_or_else(|| anyhow!("result pointer overflow"))?;
    let mut result_bytes = vec![0u8; result_len as usize];
    memory.read(&store, data_start, &mut result_bytes)?;

    let _ = free_fn.call(&mut store, (result_ptr, result_len.saturating_add(4)));
    let _ = free_fn.call(&mut store, (guest_ptr, graph_len));

    Ok(String::from_utf8(result_bytes)?)
}

/// Synchronous wrapper for backward compatibility — spawns a tokio runtime.
/// Uses a shared OnceLock runtime to avoid creating a new runtime per call.
#[tracing::instrument(level = "info", skip_all, fields(layout_id = %layout_id))]
pub fn compile_extraction_logic_sync(
    layout_id: &str,
    graph: &SpatialGraph,
    schema: &str,
    cache_dir: &Path,
) -> Result<Vec<u8>> {
    compile_extraction_logic_sync_with_flat_graph(layout_id, graph, None, schema, cache_dir)
}

/// Synchronous wrapper that also accepts a pre-serialized flat graph.
#[tracing::instrument(level = "info", skip_all, fields(layout_id = %layout_id))]
pub fn compile_extraction_logic_sync_with_flat_graph(
    layout_id: &str,
    graph: &SpatialGraph,
    flat_graph: Option<&str>,
    schema: &str,
    cache_dir: &Path,
) -> Result<Vec<u8>> {
    let config = CompilationConfig::default();
    compile_extraction_logic_sync_with_flat_graph_and_config(
        layout_id, graph, flat_graph, schema, cache_dir, &config,
    )
}

/// Synchronous wrapper that honours a caller-supplied [`CompilationConfig`]
/// (e.g. `[compilation]` from `optimus.toml` instead of the compiled defaults).
#[tracing::instrument(level = "info", skip_all, fields(layout_id = %layout_id))]
pub fn compile_extraction_logic_sync_with_config(
    layout_id: &str,
    graph: &SpatialGraph,
    schema: &str,
    cache_dir: &Path,
    config: &CompilationConfig,
) -> Result<Vec<u8>> {
    compile_extraction_logic_sync_with_flat_graph_and_config(
        layout_id, graph, None, schema, cache_dir, config,
    )
}

/// Synchronous wrapper that deduplicates concurrent cold compiles under the
/// per-layout / cross-process locks before invoking codegen or `cargo build`.
#[tracing::instrument(level = "info", skip(graph, cache_dir), fields(layout_id = %layout_id))]
pub fn compile_extraction_logic_sync_if_missing_with_flat_graph(
    layout_id: &str,
    graph: &SpatialGraph,
    flat_graph: Option<&str>,
    schema: &str,
    cache_dir: &Path,
) -> Result<Vec<u8>> {
    use std::sync::OnceLock;
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt =
        RT.get_or_init(|| tokio::runtime::Runtime::new().expect("failed to create tokio runtime"));
    let config = CompilationConfig::default();
    let mut tracker = CostTracker::default();
    rt.block_on(compile_extraction_logic_if_missing(
        layout_id,
        graph,
        flat_graph,
        schema,
        cache_dir,
        &config,
        None,
        &mut tracker,
        None,
        None,
        None,
    ))
    .map(|res| res.wasm_bytes)
    .map_err(|f| anyhow!(f.error))
}

/// Synchronous wrapper combining a pre-serialized flat graph and an explicit
/// [`CompilationConfig`].
#[tracing::instrument(level = "info", skip_all, fields(layout_id = %layout_id))]
pub fn compile_extraction_logic_sync_with_flat_graph_and_config(
    layout_id: &str,
    graph: &SpatialGraph,
    flat_graph: Option<&str>,
    schema: &str,
    cache_dir: &Path,
    config: &CompilationConfig,
) -> Result<Vec<u8>> {
    use std::sync::OnceLock;
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt =
        RT.get_or_init(|| tokio::runtime::Runtime::new().expect("failed to create tokio runtime"));
    let mut tracker = CostTracker::default();
    rt.block_on(compile_extraction_logic_with_flat_graph(
        layout_id,
        graph,
        flat_graph,
        schema,
        cache_dir,
        config,
        None,
        &mut tracker,
        None,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::SchemaField;

    fn scalar(name: &str) -> SchemaField {
        SchemaField {
            name: name.into(),
            field_type: "string".into(),
            columns: Vec::new(),
            children: Vec::new(),
        }
    }

    fn array(name: &str) -> SchemaField {
        SchemaField {
            name: name.into(),
            field_type: "array".into(),
            columns: vec![("Date".into(), "date".into())],
            children: Vec::new(),
        }
    }

    #[test]
    fn all_unknown_scalars_is_empty() {
        let fields = vec![scalar("invoice_number"), scalar("total")];
        let val = serde_json::json!({"invoice_number": "Unknown", "total": ""});
        assert!(extraction_is_empty(&val, &fields, false));
    }

    #[test]
    fn one_real_scalar_is_not_empty() {
        let fields = vec![scalar("invoice_number"), scalar("total")];
        let val = serde_json::json!({"invoice_number": "INV-1", "total": "Unknown"});
        assert!(!extraction_is_empty(&val, &fields, false));
    }

    #[test]
    fn array_only_schema_is_never_empty() {
        let fields = vec![array("transactions")];
        let val = serde_json::json!({"transactions": []});
        assert!(!extraction_is_empty(&val, &fields, false));
    }

    #[test]
    fn empty_rows_flagged_when_rows_expected() {
        let fields = vec![array("transactions")];
        let empty = serde_json::json!({"transactions": []});
        assert!(extraction_is_empty(&empty, &fields, true));
        let with_rows = serde_json::json!({"transactions": [{"date": "26-Jun-2025"}]});
        assert!(!extraction_is_empty(&with_rows, &fields, true));
    }

    #[test]
    fn rows_present_with_unknown_scalars_is_not_empty() {
        // Transaction statements: the rows are what matter; all-"Unknown"
        // scalars must not mark the extraction as empty.
        let fields = vec![scalar("account_number"), array("transactions")];
        let val = serde_json::json!({
            "account_number": "Unknown",
            "transactions": [{"date": "26-Jun-2025"}],
        });
        assert!(!extraction_is_empty(&val, &fields, true));
    }

    #[test]
    fn empty_schema_is_never_empty() {
        assert!(!extraction_is_empty(&serde_json::json!({}), &[], false));
    }

    #[test]
    fn schema_matches_requires_all_fields() {
        let fields = vec![scalar("a"), scalar("b")];
        assert!(schema_matches(
            &serde_json::json!({"a": "1", "b": "2"}),
            &fields
        ));
        assert!(!schema_matches(&serde_json::json!({"a": "1"}), &fields));
        assert!(!schema_matches(
            &serde_json::json!({"a": "1", "b": "2", "unrequested": "3"}),
            &fields,
        ));
    }

    #[test]
    fn array_field_requires_column_keys() {
        let field = array("transactions");
        let ok = serde_json::json!({"transactions": [{"date": "26-Jun-2025"}]});
        let bad = serde_json::json!({"transactions": [{"amount": "1"}]});
        assert!(field_matches(&ok, &field));
        assert!(!field_matches(&bad, &field));
    }

    #[test]
    fn cost_guard_uses_zero_delta_per_layout_budget() {
        let config = CompilationConfig::default(); // 50 cents per layout
        let mut tracker = CostTracker::default();
        assert!(!cost_limit_exceeded(&tracker, "layout-a", &config));

        tracker.record(
            "layout-a",
            &TokenUsage {
                estimated_cost_cents: 50,
                ..Default::default()
            },
        );
        // Exactly at budget is not "would exceed".
        assert!(!cost_limit_exceeded(&tracker, "layout-a", &config));

        tracker.record(
            "layout-a",
            &TokenUsage {
                estimated_cost_cents: 1,
                ..Default::default()
            },
        );
        assert!(cost_limit_exceeded(&tracker, "layout-a", &config));
        // Budgets are per layout, not shared.
        assert!(!cost_limit_exceeded(&tracker, "layout-b", &config));
    }

    #[test]
    fn empty_wasm_module_has_no_extract_export() {
        // Minimal valid WASM header: a fix recompile that builds this must be
        // rejected before `run_wasm_module` is asked for `extract`.
        let exports = wasm_exports(b"\0asm\x01\0\0\0").expect("valid empty module");
        assert!(!exports.iter().any(|e| e == "extract"), "{exports:?}");
    }

    #[test]
    fn persist_bytes_atomically_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("artifact.wasm");

        persist_bytes_atomically(dir.path(), &dest, b"hello").expect("atomic publish");

        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["artifact.wasm".to_string()],
            "the staging file must be renamed into place, not left behind"
        );
    }

    /// The advisory file lock is what serializes CLI + desktop compiles of one
    /// layout. Drive it through the production helper: a held lock starves the
    /// other handle until its timeout expires, and dropping the holder hands the
    /// lock over. No second process is needed — both `flock` (Unix) and
    /// `LockFileEx` (Windows) conflict across handles.
    #[tokio::test]
    #[cfg(any(unix, windows))]
    async fn cross_process_lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "f".repeat(64);
        let lock_path = compile_lock_path(dir.path(), &layout_id).unwrap();
        let expected_name = format!("{}.lock", layout_id);
        assert_eq!(
            lock_path.file_name().and_then(|n| n.to_str()),
            Some(expected_name.as_str())
        );

        let holder = acquire_compile_lock_file(&lock_path, Duration::from_secs(60))
            .await
            .expect("holder acquisition must not error")
            .expect("uncontended lock must be granted");

        // Real (not paused) 50 ms budget: the waiter must give up instead of
        // hanging the task or blocking a worker thread.
        let contended = acquire_compile_lock_file(&lock_path, Duration::from_millis(50))
            .await
            .expect("contention must be reported as a timeout, not an error");
        assert!(
            contended.is_none(),
            "second compile must time out while the first holds the lock"
        );

        drop(holder);
        let handed_over = acquire_compile_lock_file(&lock_path, Duration::from_secs(5))
            .await
            .expect("handover must not error")
            .expect("lock must be granted once the holder drops");
        drop(handed_over);
    }

    #[test]
    fn compile_lock_path_rejects_non_canonical_id() {
        let dir = tempfile::tempdir().unwrap();
        assert!(compile_lock_path(dir.path(), "../evil").is_err());
        assert!(compile_lock_path(dir.path(), "short").is_err());
        assert!(compile_lock_path(dir.path(), &"A".repeat(64)).is_err());
        // Canonical ids map to `{cache_dir}/{id}.lock`; no path traversal.
        let ok = compile_lock_path(dir.path(), &"a".repeat(64)).unwrap();
        assert_eq!(ok.parent(), Some(dir.path()));
    }

    #[test]
    fn manifest_json_binds_wasm_hash_and_round_trips() {
        let manifest = LayoutManifest {
            layout_id: "e".repeat(64),
            schema: r#"{"invoice_number":"string"}"#.into(),
            flat_graph: String::new(),
            model: "offline".into(),
            compile_attempts: 1,
            extraction_attempts: 0,
            llm_fix_count: 0,
            token_usage: TokenUsage::default(),
            created_at: "2026-01-01T00:00:00Z".into(),
            cache_version: CACHE_VERSION,
        };
        let wasm = b"\0asm\x01\0\0\0";
        let json = manifest_json(&manifest, wasm).expect("manifest serializes");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();

        let hash = value["wasm_blake3"].as_str().expect("wasm_blake3 string");
        assert_eq!(hash.len(), 64, "blake3 hex must be 64 chars: {hash}");
        assert!(
            hash.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "blake3 hex must be lowercase: {hash}"
        );
        assert_eq!(hash, blake3::hash(wasm).to_hex().to_string());

        // The object must be exactly the manifest's own keys plus `wasm_blake3`.
        // `LayoutManifest` must not already own that key: `manifest_json` inserts
        // it unconditionally, so a future field of that name would be overwritten.
        let manifest_keys: std::collections::BTreeSet<String> = serde_json::to_value(&manifest)
            .unwrap()
            .as_object()
            .expect("manifest serializes to an object")
            .keys()
            .cloned()
            .collect();
        let actual_keys: std::collections::BTreeSet<String> = value
            .as_object()
            .expect("manifest JSON is an object")
            .keys()
            .cloned()
            .collect();
        assert!(
            !manifest_keys.contains("wasm_blake3"),
            "LayoutManifest must not own wasm_blake3; the JSON insert would overwrite it"
        );
        let mut expected_keys = manifest_keys.clone();
        expected_keys.insert("wasm_blake3".into());
        assert_eq!(actual_keys, expected_keys);
        assert_eq!(
            actual_keys.len(),
            manifest_keys.len() + 1,
            "manifest JSON must have exactly one extra key"
        );

        // The key is JSON-only: `LayoutManifest` still deserializes unchanged.
        let parsed: LayoutManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.layout_id, manifest.layout_id);
        assert_eq!(parsed.cache_version, CACHE_VERSION);
    }

    #[test]
    fn compiler_rejects_non_canonical_layout_id() {
        let dir = tempfile::tempdir().unwrap();
        let graph = optimus_core::build_spatial_graph(Vec::new());
        let err = compile_extraction_logic_sync("../evil", &graph, "{}", dir.path())
            .expect_err("hostile layout id must be rejected");
        assert!(err.to_string().contains("invalid layout id"), "{err}");
    }

    #[test]
    fn prepare_temp_crate_replaces_stale_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let crate_dir = dir.path().join("temp_crate_layout");
        std::fs::create_dir_all(crate_dir.join("src")).unwrap();
        // Simulate a temp crate left behind by a crash / older app version.
        std::fs::write(crate_dir.join("Cargo.toml"), "stale manifest").unwrap();
        std::fs::write(crate_dir.join("src/optimus_guest.rs"), "stale guest").unwrap();

        prepare_temp_crate(&crate_dir, "abc123").unwrap();

        let manifest = std::fs::read_to_string(crate_dir.join("Cargo.toml")).unwrap();
        assert!(manifest.contains("name = \"optw_abc123\""));
        let guest = std::fs::read_to_string(crate_dir.join("src/optimus_guest.rs")).unwrap();
        assert_eq!(guest, GUEST_SRC);

        write_guest_lib(&crate_dir.join("src"), "fn extract() {}").unwrap();
        let lib = std::fs::read_to_string(crate_dir.join("src/lib.rs")).unwrap();
        assert!(lib.contains("mod optimus_guest;"));
        assert!(lib.contains("fn extract() {}"));
    }

    #[tokio::test]
    async fn invalid_rust_after_extraction_fix_returns_to_compile_repair() {
        struct RepairLlm {
            replies: std::sync::Mutex<std::collections::VecDeque<(&'static str, String)>>,
        }

        #[async_trait::async_trait]
        impl LlmProvider for RepairLlm {
            async fn complete(&self, system: &str, _user: &str) -> Result<(String, TokenUsage)> {
                let (expected_system, code) = self.replies.lock().unwrap().pop_front().unwrap();
                assert_eq!(system, expected_system);
                Ok((code, TokenUsage::default()))
            }

            fn model_name(&self) -> &str {
                "scripted-repair"
            }

            fn cost_config(&self) -> (f64, f64) {
                (0.0, 0.0)
            }
        }

        let schema = r#"{"invoice_number":"string"}"#;
        let (valid_code, _) = codegen::generate_guest_rust_code(schema, "", None, None, None, None)
            .await
            .unwrap();
        let llm = RepairLlm {
            replies: std::sync::Mutex::new(std::collections::VecDeque::from([
                (
                    templates::CODE_GENERATION_SYSTEM,
                    valid_code.replace("invoice_number", "wrong_field"),
                ),
                (
                    templates::EXTRACTION_FIX_SYSTEM,
                    "pub fn extract() { let = ; }".into(),
                ),
                (
                    templates::COMPILATION_FIX_SYSTEM,
                    format!("```rust\n{valid_code}\n```"),
                ),
            ])),
        };
        let span = |text: &str, x0: f32| TextSpan {
            text: text.into(),
            x0,
            x1: x0 + 90.0,
            y0: 700.0,
            y1: 715.0,
            page: Some(1),
            font_size: 10.0,
            is_bold: false,
            is_italic: false,
        };
        let graph = optimus_core::build_spatial_graph([
            span("Invoice Number:", 50.0),
            span("INV-2026-101", 180.0),
        ]);
        let cache = tempfile::tempdir().unwrap();
        let result = compile_extraction_logic_detailed(
            &"d".repeat(64),
            &graph,
            None,
            schema,
            cache.path(),
            &CompilationConfig::default(),
            Some(&llm),
            &mut CostTracker::default(),
            None,
            None,
            None,
        )
        .await
        .expect("repair after a compilation failure should produce valid output");
        assert_eq!(result.manifest.extraction_attempts, 3);
        assert_eq!(result.manifest.llm_fix_count, 2);
        assert!(llm.replies.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn compile_detailed_preserves_source_stderr_and_attempts_on_invalid_code() {
        struct InvalidCodeLlm {
            code: String,
        }

        #[async_trait::async_trait]
        impl LlmProvider for InvalidCodeLlm {
            async fn complete(&self, _system: &str, _user: &str) -> Result<(String, TokenUsage)> {
                Ok((self.code.clone(), TokenUsage::default()))
            }

            fn model_name(&self) -> &str {
                "mock-invalid"
            }

            fn cost_config(&self) -> (f64, f64) {
                (0.0, 0.0)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let layout_id = "a".repeat(64);
        let graph = optimus_core::build_spatial_graph(Vec::new());
        let previous_wasm = dir.path().join(format!("{layout_id}.wasm"));
        let previous_manifest = dir.path().join(&layout_id).join("manifest.json");
        fs::create_dir_all(previous_manifest.parent().unwrap()).unwrap();
        fs::write(&previous_wasm, b"published wasm").unwrap();
        fs::write(&previous_manifest, b"published manifest").unwrap();
        let invalid_code = "// not valid rust and missing extract entry point";
        let llm = InvalidCodeLlm {
            code: invalid_code.to_string(),
        };
        let cfg = CompilationConfig {
            max_compile_retries: 1,
            retry_backoff_ms: 0,
            ..CompilationConfig::default()
        };
        let mut tracker = CostTracker::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let err = compile_extraction_logic_detailed(
            &layout_id,
            &graph,
            None,
            r#"{"invoice_number":"string"}"#,
            dir.path(),
            &cfg,
            Some(&llm),
            &mut tracker,
            None,
            None,
            Some(&tx),
        )
        .await
        .expect_err("invalid Rust code must fail compilation");

        assert_eq!(fs::read(previous_wasm).unwrap(), b"published wasm");
        assert_eq!(fs::read(previous_manifest).unwrap(), b"published manifest");
        assert_eq!(err.last_source_code, invalid_code);
        assert!(
            err.last_stderr.contains("extract"),
            "stderr: {}",
            err.last_stderr
        );
        assert_eq!(err.attempts.len(), 1);
        assert_eq!(err.attempts[0].phase, "compile");
        assert!(!err.attempts[0].success);
        assert_eq!(err.attempts[0].code_snapshot, invalid_code);
        assert!(err.to_string().contains("Compilation failed"));

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(matches!(
            events.first(),
            Some(CompileProgressEvent::CodeGenerated { code, model, .. })
                if code == invalid_code && model == "mock-invalid"
        ));
        assert!(matches!(
            events.get(1),
            Some(CompileProgressEvent::CompileAttempt {
                attempt: 1,
                success: false,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn compile_detailed_offline_cost_limit_preserves_generated_source() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "b".repeat(64);
        let graph = optimus_core::build_spatial_graph(Vec::new());
        let cfg = CompilationConfig {
            max_cost_per_layout_cents: 1,
            ..CompilationConfig::default()
        };
        let mut tracker = CostTracker::default();
        tracker.record(
            &layout_id,
            &TokenUsage {
                estimated_cost_cents: 5,
                ..Default::default()
            },
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let err = compile_extraction_logic_detailed(
            &layout_id,
            &graph,
            None,
            r#"{"invoice_number":"string"}"#,
            dir.path(),
            &cfg,
            None,
            &mut tracker,
            None,
            None,
            Some(&tx),
        )
        .await
        .expect_err("over-budget compile must fail");

        assert!(err.to_string().contains("Cost limit exceeded"), "{err}");
        assert!(
            err.last_source_code.contains("pub extern \"C\" fn extract"),
            "offline generated code should be preserved: {}",
            err.last_source_code
        );
        assert!(err.attempts.is_empty());

        let ev = rx.try_recv().expect("CodeGenerated event expected");
        assert!(matches!(
            ev,
            CompileProgressEvent::CodeGenerated { model, .. } if model == "offline"
        ));
    }

    #[test]
    fn compile_attempts_persist_and_load_rejects_non_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "d".repeat(64);
        let artifact_dir = dir.path().join(&layout_id);
        std::fs::create_dir_all(&artifact_dir).unwrap();

        let attempts = vec![
            CompileAttemptLog {
                attempt: 1,
                phase: "compile".into(),
                duration_ms: 42,
                success: true,
                stderr: String::new(),
                code_snapshot: "pub extern \"C\" fn extract() {}".into(),
            },
            CompileAttemptLog {
                attempt: 1,
                phase: "validation".into(),
                duration_ms: 7,
                success: true,
                stderr: String::new(),
                code_snapshot: "pub extern \"C\" fn extract() {}".into(),
            },
        ];

        persist_compile_attempts(&artifact_dir, &attempts);
        assert!(artifact_dir.join("compile_attempts.json").exists());

        let loaded = load_compile_attempts(&layout_id, dir.path());
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].phase, "compile");
        assert_eq!(loaded[0].duration_ms, 42);
        assert_eq!(loaded[1].phase, "validation");

        // Missing layout returns empty.
        assert!(load_compile_attempts(&"e".repeat(64), dir.path()).is_empty());

        // Non-canonical layout IDs must be rejected before joining into cache paths.
        assert!(load_compile_attempts("../evil", dir.path()).is_empty());
        assert!(load_compile_attempts("too_short", dir.path()).is_empty());
        assert!(load_compile_attempts(&"A".repeat(64), dir.path()).is_empty());
    }

    #[tokio::test]
    async fn perturbation_oracle_rejects_hardcoded_extractor() {
        struct HardcodedLlm;
        #[async_trait::async_trait]
        impl LlmProvider for HardcodedLlm {
            async fn complete(&self, _system: &str, _user: &str) -> Result<(String, TokenUsage)> {
                Ok((
                    r#"
use optimus_guest::*;
#[no_mangle]
pub extern "C" fn extract(_ptr: *const u8, _len: usize) -> *mut u8 {
    let bytes = emit_json(&[("invoice_number", "INV-2026-001")]);
    Box::into_raw(bytes.into_boxed_slice()) as *mut u8
}
"#
                    .to_string(),
                    TokenUsage::default(),
                ))
            }
            fn model_name(&self) -> &str {
                "hardcoded-mock"
            }
            fn cost_config(&self) -> (f64, f64) {
                (0.0, 0.0)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let layout_id = "f".repeat(64);
        let spans = vec![
            TextSpan {
                text: "Invoice Number:".into(),
                x0: 50.0,
                y0: 700.0,
                x1: 150.0,
                y1: 712.0,
                page: Some(1),
                font_size: 12.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "INV-2026-001".into(),
                x0: 180.0,
                y0: 700.0,
                x1: 270.0,
                y1: 712.0,
                page: Some(1),
                font_size: 12.0,
                is_bold: false,
                is_italic: false,
            },
        ];
        let graph = optimus_core::build_spatial_graph(spans);
        let config = CompilationConfig {
            max_extraction_retries: 1,
            retry_backoff_ms: 0,
            ..Default::default()
        };
        let mut tracker = CostTracker::default();
        let llm = HardcodedLlm;
        let failure = compile_extraction_logic_detailed(
            &layout_id,
            &graph,
            None,
            r#"{"invoice_number":"string"}"#,
            dir.path(),
            &config,
            Some(&llm),
            &mut tracker,
            None,
            None,
            None,
        )
        .await
        .expect_err("hardcoded literal extractor must be rejected by perturbation oracle");
        assert!(
            failure
                .last_stderr
                .contains("Perturbation validation failed"),
            "unexpected failure detail: {}",
            failure.last_stderr
        );
        assert!(!dir.path().join(format!("{layout_id}.wasm")).exists());
    }
}
