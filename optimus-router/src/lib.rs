use optimus_core::TextSpan;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const MAX_ANCHORS: usize = 5;

/// Layout IDs are BLAKE3 256-bit hashes formatted as 64 lowercase hex chars.
/// Validate before using one in a filesystem path: an unvalidated id allows
/// path traversal (`../../evil`) via `cache_dir.join(format!("{}.wasm", id))`.
pub fn is_valid_layout_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Process-wide default detector. `AnchorDetector::default()` allocates ~27
/// strings; building it per span-page (as `extract_anchors*` did) was pure waste.
fn default_detector() -> &'static AnchorDetector {
    static DEFAULT: OnceLock<AnchorDetector> = OnceLock::new();
    DEFAULT.get_or_init(AnchorDetector::default)
}

/// A detected layout anchor with position and page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Anchor {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub page: usize,
}

/// Configurable anchor detector with keywords and regex patterns.
#[derive(Debug, Clone)]
pub struct AnchorDetector {
    pub min_confidence: f32,
    pub custom_keywords: Vec<String>,
    pub custom_patterns: Vec<regex::Regex>,
    /// Precomputed lowercase forms of `custom_keywords`: (full lowercase,
    /// split words). Avoids allocating a lowercased copy of every keyword on
    /// every `detect_anchor` call (once per span).
    prepared_keywords: Vec<(String, Vec<String>)>,
}

fn prepare_keywords(keywords: &[String]) -> Vec<(String, Vec<String>)> {
    keywords
        .iter()
        .map(|kw| {
            let lower = kw.to_lowercase();
            let words = lower.split_whitespace().map(|w| w.to_string()).collect();
            (lower, words)
        })
        .collect()
}

impl Default for AnchorDetector {
    fn default() -> Self {
        let custom_keywords: Vec<String> = vec![
            "invoice".into(),
            "total".into(),
            "date".into(),
            "bill to".into(),
            "ship to".into(),
            "amount".into(),
            "quantity".into(),
            "unit price".into(),
            "description".into(),
        ];
        let prepared_keywords = prepare_keywords(&custom_keywords);
        Self {
            min_confidence: 0.5,
            custom_keywords,
            custom_patterns: vec![],
            prepared_keywords,
        }
    }
}

impl AnchorDetector {
    #[tracing::instrument]
    pub fn new() -> Self {
        Self::default()
    }

    #[tracing::instrument(skip_all)]
    pub fn with_keywords(keywords: Vec<String>) -> Self {
        let mut base = Self::default();
        base.custom_keywords.extend(keywords);
        base.prepared_keywords = prepare_keywords(&base.custom_keywords);
        base
    }

    #[tracing::instrument(skip_all)]
    pub fn with_patterns(patterns: Vec<String>) -> Self {
        let compiled = patterns
            .into_iter()
            .filter_map(|p| match regex::Regex::new(&p) {
                Ok(re) => Some(re),
                Err(e) => {
                    tracing::warn!("ignoring invalid anchor pattern {:?}: {}", p, e);
                    None
                }
            })
            .collect();
        Self {
            custom_patterns: compiled,
            ..Self::default()
        }
    }
}

/// Identifies if a given text span acts as a potential static layout anchor.
/// Flags elements ending in colons, entirely uppercase letters, or matching common keywords.
#[inline]
pub fn is_potential_anchor(text: &str) -> bool {
    detect_anchor(default_detector(), text)
}

#[inline]
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if hb.len() < nb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

/// Detects anchors using a custom detector configuration.
pub fn detect_anchor(detector: &AnchorDetector, text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    // 1. Ends with a colon (e.g. "Invoice Number:")
    if trimmed.ends_with(':') {
        return true;
    }

    // 2. Entirely uppercase (e.g. "INVOICE") - must not contain digits to exclude dynamic codes.
    // Fused single pass over bytes (ASCII fast path) or chars.
    let (has_letters, all_upper, has_digits) = if trimmed.is_ascii() {
        let mut letters = false;
        let mut upper = true;
        let mut digits = false;
        for &b in trimmed.as_bytes() {
            if b.is_ascii_alphabetic() {
                letters = true;
                if b.is_ascii_lowercase() {
                    upper = false;
                }
            } else if b.is_ascii_digit() {
                digits = true;
            }
        }
        (letters, upper, digits)
    } else {
        let mut letters = false;
        let mut upper = true;
        let mut digits = false;
        for c in trimmed.chars() {
            if c.is_alphabetic() {
                letters = true;
                if !c.is_uppercase() {
                    upper = false;
                }
            } else if c.is_numeric() {
                digits = true;
            }
        }
        (letters, upper, digits)
    };
    if has_letters && all_upper && !has_digits {
        return true;
    }

    // 3. Regex Patterns
    for pattern in &detector.custom_patterns {
        if pattern.is_match(trimmed) {
            return true;
        }
    }

    // 4. Common headers (word-boundary case-insensitive check). Uses ASCII
    // case-insensitive comparison without allocating when both sides are ASCII.
    let mut lower_buf: Option<String> = None;
    for (full, words) in &detector.prepared_keywords {
        if trimmed.is_ascii() && full.is_ascii() {
            if words.len() == 1 {
                if trimmed
                    .split_whitespace()
                    .any(|w| w.eq_ignore_ascii_case(words[0].as_str()))
                {
                    return true;
                }
            } else if contains_ignore_ascii_case(trimmed, full.as_str()) {
                return true;
            }
        } else {
            let lower = lower_buf.get_or_insert_with(|| trimmed.to_lowercase());
            if words.len() == 1 {
                if lower.split_whitespace().any(|w| w == words[0]) {
                    return true;
                }
            } else if lower.contains(full.as_str()) {
                return true;
            }
        }
    }

    false
}

/// Extracts sorted anchors on the first page, sorted top-to-bottom and left-to-right.
#[tracing::instrument(skip_all)]
pub fn extract_anchors(spans: &[TextSpan]) -> Vec<Anchor> {
    extract_anchors_with_detector_page(spans, default_detector(), 0)
}

/// Extracts sorted anchors using a custom detector for a specific page.
#[tracing::instrument(skip_all)]
pub fn extract_anchors_with_detector_page(
    spans: &[TextSpan],
    detector: &AnchorDetector,
    page: usize,
) -> Vec<Anchor> {
    let mut anchors = Vec::new();
    for s in spans {
        if detect_anchor(detector, &s.text) {
            anchors.push(Anchor {
                text: s.text.clone(),
                x: (s.x0 + s.x1) / 2.0,
                y: (s.y0 + s.y1) / 2.0,
                page,
            });
        }
    }

    anchors.sort_by(|a, b| {
        a.page
            .cmp(&b.page)
            .then_with(|| b.y.partial_cmp(&a.y).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.text.cmp(&b.text))
    });

    anchors
}

/// Extracts sorted anchors using a custom detector for the first page (backward compat).
#[tracing::instrument(skip_all)]
pub fn extract_anchors_with_detector(spans: &[TextSpan], detector: &AnchorDetector) -> Vec<Anchor> {
    extract_anchors_with_detector_page(spans, detector, 0)
}

/// Extracts anchors across multiple pages.
#[tracing::instrument(skip_all)]
pub fn extract_anchors_multi_page(spans_by_page: &[Vec<TextSpan>]) -> Vec<Anchor> {
    let mut anchors = Vec::new();
    let detector = default_detector();
    for (page, spans) in spans_by_page.iter().enumerate() {
        anchors.extend(extract_anchors_with_detector_page(spans, detector, page));
    }
    anchors.sort_by(|a, b| {
        a.page
            .cmp(&b.page)
            .then_with(|| b.y.partial_cmp(&a.y).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.text.cmp(&b.text))
    });
    anchors
}

/// Extracts anchors from only the first page for performance short-circuit.
#[tracing::instrument(skip_all)]
pub fn extract_anchors_first_page(spans_by_page: &[Vec<TextSpan>]) -> Vec<Anchor> {
    if let Some(first_page_spans) = spans_by_page.first() {
        extract_anchors(first_page_spans)
    } else {
        Vec::new()
    }
}

/// Relative distance vectors (dx, dy) between consecutive anchors.
fn distances_from_anchors(anchors: &[Anchor]) -> Vec<(f32, f32)> {
    let mut distances = Vec::with_capacity(anchors.len().saturating_sub(1));
    for i in 0..anchors.len().saturating_sub(1) {
        let dx = anchors[i + 1].x - anchors[i].x;
        let dy = anchors[i + 1].y - anchors[i].y;
        distances.push((dx, dy));
    }
    distances
}

/// Extracts top `MAX_ANCHORS` anchors in reading order without allocating/sorting
/// every anchor across the entire document.
fn extract_top_anchors(spans: &[TextSpan], detector: &AnchorDetector, page: usize) -> Vec<Anchor> {
    let mut top: Vec<(f32, f32, usize)> = Vec::with_capacity(MAX_ANCHORS + 1);
    for (idx, s) in spans.iter().enumerate() {
        if !detect_anchor(detector, &s.text) {
            continue;
        }
        let x = (s.x0 + s.x1) / 2.0;
        let y = (s.y0 + s.y1) / 2.0;
        let cmp_key = |a: &(f32, f32, usize), b: &(f32, f32, usize)| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| spans[a.2].text.cmp(&spans[b.2].text))
        };
        let cand = (x, y, idx);
        let pos = top
            .binary_search_by(|item| cmp_key(item, &cand))
            .unwrap_or_else(|e| e);
        if pos < MAX_ANCHORS {
            top.insert(pos, cand);
            if top.len() > MAX_ANCHORS {
                top.pop();
            }
        }
    }
    top.into_iter()
        .map(|(x, y, idx)| Anchor {
            text: spans[idx].text.clone(),
            x,
            y,
            page,
        })
        .collect()
}

/// Computes the relative distance vector (dx, dy) between top N anchors.
/// This is the layout-invariant fingerprint used by calculate_layout_id.
#[tracing::instrument(skip_all)]
pub fn compute_anchor_distances(spans: &[TextSpan]) -> Vec<(f32, f32)> {
    let top_anchors = extract_top_anchors(spans, default_detector(), 0);
    distances_from_anchors(&top_anchors)
}

/// Generates a cryptographic BLAKE3 Layout_ID hash representing the document layout.
/// Computes the invariant relative distance (dx, dy) vector between the top N static anchors.
#[tracing::instrument(level = "debug", skip_all, fields(span_count = spans.len()))]
pub fn calculate_layout_id(spans: &[TextSpan]) -> String {
    let top_anchors = extract_top_anchors(spans, default_detector(), 0);

    if top_anchors.len() < 2 {
        // No layout fingerprint is possible with fewer than two anchors.
        // Hash a full content signature (text, page, coordinates) instead of
        // only the total text length + first/last coordinates: documents with
        // identical shapes but different text must not share a layout id, or
        // they would silently reuse each other's cached extractor.
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"fallback-content-signature");
        hasher.update(&(spans.len() as u64).to_le_bytes());
        for s in spans {
            hasher.update(&(s.text.len() as u64).to_le_bytes());
            hasher.update(s.text.as_bytes());
            hasher.update(&s.page.unwrap_or(0).to_le_bytes());
            hasher.update(&s.x0.to_bits().to_le_bytes());
            hasher.update(&s.y0.to_bits().to_le_bytes());
            hasher.update(&s.x1.to_bits().to_le_bytes());
            hasher.update(&s.y1.to_bits().to_le_bytes());
        }
        return hasher.finalize().to_hex().to_string();
    }

    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64];
    for i in 0..top_anchors.len() - 1 {
        let dx = top_anchors[i + 1].x - top_anchors[i].x;
        let dy = top_anchors[i + 1].y - top_anchors[i].y;
        let mut cursor = std::io::Cursor::new(&mut buf[..]);
        if write!(cursor, "{:.2},{:.2};", dx, dy).is_ok() {
            let written = cursor.position() as usize;
            hasher.update(&buf[..written]);
        } else {
            let vector_str = format!("{:.2},{:.2};", dx, dy);
            hasher.update(vector_str.as_bytes());
        }
    }

    hasher.finalize().to_hex().to_string()
}

/// Lock-free, directory-backed layout cache.
///
/// Maps `layout_id` → `{cache_dir}/{layout_id}.wasm`, the file the compiler
/// already writes. There is no database and no exclusive lock: any number of
/// processes may share a cache directory. `store` publishes bytes with an
/// atomic rename, so readers never observe a partially written module.
pub struct LayoutDb {
    path: PathBuf,
}

/// Error returned when a caller passes a non-canonical layout id.
///
/// `is_valid_layout_id` is the only path-traversal defence: every entry point
/// that joins an id into a path validates first.
fn invalid_layout_id(layout_id: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("invalid layout id: {}", layout_id),
    )
}

/// A minimal valid module header: magic plus the version-1 encoding.
const WASM_HEADER: [u8; 8] = *b"\0asm\x01\0\0\0";

/// Reads the eight-byte WASM header (magic + version).
///
/// `Ok(None)` means the file does not exist; `Ok(Some(false))` means it exists
/// but is empty, truncated, or not a WASM module. Checking the version as well
/// as the magic catches truncation that leaves the first four bytes intact.
fn wasm_magic_ok(path: &Path) -> std::io::Result<Option<bool>> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut header = [0u8; 8];
    Ok(Some(match file.read_exact(&mut header) {
        Ok(()) => header == WASM_HEADER,
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => false,
        Err(e) => return Err(e),
    }))
}

impl LayoutDb {
    /// Opens the cache rooted at `path`.
    ///
    /// Does **not** create `path`: read-only callers (`cache list`, `cache
    /// clear`) must not materialise an empty cache directory.
    #[tracing::instrument(skip_all)]
    pub fn open(path: &Path) -> std::io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    /// Validates `layout_id` and resolves `{self.path}/{layout_id}.wasm`.
    fn wasm_path(&self, layout_id: &str) -> std::io::Result<PathBuf> {
        if !is_valid_layout_id(layout_id) {
            return Err(invalid_layout_id(layout_id));
        }
        Ok(self.path.join(format!("{}.wasm", layout_id)))
    }

    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn lookup(&self, layout_id: &str) -> std::io::Result<Option<Vec<u8>>> {
        let wasm_path = self.wasm_path(layout_id)?;
        match fs::read(&wasm_path) {
            // Match `contains`/`is_layout_cached`: an interrupted write that left
            // a 0-byte artifact is a cache miss, not a valid module.
            Ok(bytes) if bytes.is_empty() => Ok(None),
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Stores compiled WASM bytes under `layout_id`.
    ///
    /// **Compatibility/test API.** Production `.wasm` writes go through the
    /// compiler in `optimus-agent` (`persist_bytes_atomically`); this method
    /// keeps the round-trip contract for tests and external callers. Staging
    /// permissions and stale-temp sweeping are delegated to
    /// [`optimus_core::staging_tempfile`] and
    /// [`optimus_core::sweep_stale_temp_files`] so every writer shares one
    /// implementation.
    ///
    /// Callers must pass a canonical layout id (`is_valid_layout_id`) — e.g. the
    /// output of [`calculate_layout_id`]. Non-canonical ids (including
    /// `../../evil`) are rejected with [`std::io::ErrorKind::InvalidInput`]
    /// rather than being joined into a path.
    ///
    /// The bytes are written to a temporary file in `self.path` and published
    /// with `persist` (an atomic replace), so a concurrent reader sees either
    /// the previous module or the new one, never a partial write. Stale staging
    /// files left by a crash are swept first.
    #[tracing::instrument(skip(self, wasm_bytes), fields(layout_id = %layout_id))]
    pub fn store(&self, layout_id: &str, wasm_bytes: &[u8]) -> std::io::Result<()> {
        let wasm_path = self.wasm_path(layout_id)?;
        fs::create_dir_all(&self.path)?;
        optimus_core::sweep_stale_temp_files(&self.path, optimus_core::STALE_TEMP_MAX_AGE);
        let mut tmp = optimus_core::staging_tempfile(&self.path)?;
        tmp.write_all(wasm_bytes)?;
        tmp.flush()?;
        // Flush the data to the filesystem before the rename makes it visible:
        // a crash must not publish a header that is intact while the body is not.
        tmp.as_file().sync_all()?;

        // On Windows `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` can fail with
        // ERROR_ACCESS_DENIED while another process replaces the same module.
        // Two writers for one layout are expected (CLI + GPUI), so retry briefly
        // rather than failing the extraction.
        let mut delay = std::time::Duration::from_millis(2);
        for _ in 0..5 {
            match tmp.persist(&wasm_path) {
                Ok(_) => return Ok(()),
                Err(e) if e.error.kind() == ErrorKind::PermissionDenied => {
                    tmp = e.file;
                    std::thread::sleep(delay);
                    delay *= 2;
                }
                Err(e) => return Err(e.error),
            }
        }
        tmp.persist(&wasm_path).map(|_| ()).map_err(|e| e.error)
    }

    /// Existence check that does not copy the (potentially large) WASM blob out
    /// of the cache, unlike `lookup`. A 0-byte artifact (an interrupted write)
    /// does not count as present.
    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn contains(&self, layout_id: &str) -> std::io::Result<bool> {
        let wasm_path = self.wasm_path(layout_id)?;
        match fs::metadata(&wasm_path) {
            Ok(meta) => Ok(meta.len() > 0),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Lists cached layout ids, sorted.
    ///
    /// Files whose stem is not a canonical 64-char lowercase hex id are
    /// filtered out: callers join these strings into `cache_dir` paths, so a
    /// legacy or corrupted name must never escape as a path component. Returns
    /// an empty list when the directory does not exist.
    #[tracing::instrument(skip(self))]
    pub fn list_layouts(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.path) else {
            return Vec::new();
        };
        let mut layouts: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            // A directory named `<64hex>.wasm` is not a cached module; listing it
            // would surface an id that no remove/read path can ever clear.
            .filter(|entry| entry.file_type().map(|t| t.is_file()).unwrap_or(false))
            .filter_map(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_suffix(".wasm"))
                    .map(str::to_owned)
            })
            .filter(|id| is_valid_layout_id(id))
            .collect();
        layouts.sort();
        layouts
    }

    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn remove(&self, layout_id: &str) -> std::io::Result<()> {
        let wasm_path = self.wasm_path(layout_id)?;
        match fs::remove_file(&wasm_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn validate_layout(&self, layout_id: &str) -> LayoutHealth {
        if !is_valid_layout_id(layout_id) {
            return LayoutHealth {
                layout_id: layout_id.to_string(),
                wasm_ok: false,
                manifest_ok: false,
                source_ok: false,
            };
        }
        let wasm_path = self.path.join(format!("{}.wasm", layout_id));
        let manifest_path = self.path.join(layout_id).join("manifest.json");
        let source_path = self.path.join(layout_id).join("source.rs");

        // `metadata()` success already implies existence; the extra `exists()`
        // was a redundant (and racy) syscall. `wasm_ok` matches `repair_layout`
        // and `is_layout_cached`: the 8-byte magic+version header must be present.
        let wasm_ok = matches!(wasm_magic_ok(&wasm_path), Ok(Some(true)));
        let manifest_ok = manifest_path.exists();
        let source_ok = source_path.exists();

        LayoutHealth {
            layout_id: layout_id.to_string(),
            wasm_ok,
            manifest_ok,
            source_ok,
        }
    }

    /// Validates a layout's cached module, pruning unusable artifacts.
    ///
    /// Without a database there is nothing to restore from: a missing or
    /// corrupt `.wasm` can only be recompiled. In that case `{layout_id}.wasm`
    /// and `{cache_dir}/{layout_id}/` are deleted so the next run misses the
    /// cache and recompiles, and an `Err` explains why.
    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn repair_layout(&self, layout_id: &str) -> Result<(), String> {
        // Validate before joining into a path — `repair_layout` can remove the
        // artifact directory on the failure path.
        if !is_valid_layout_id(layout_id) {
            return Err(format!("invalid layout id: {}", layout_id));
        }
        let wasm_path = self.path.join(format!("{}.wasm", layout_id));
        let artifact_dir = self.path.join(layout_id);

        let reason = match wasm_magic_ok(&wasm_path) {
            Ok(Some(true)) => return Ok(()),
            Ok(Some(false)) => "not a WASM module",
            Ok(None) => "no WASM bytes found",
            Err(e) => return Err(format!("read {:?}: {}", wasm_path, e)),
        };

        let _ = fs::remove_file(&wasm_path);
        let _ = fs::remove_dir_all(&artifact_dir);
        Err(format!("Cannot repair {}: {}", layout_id, reason))
    }
}

#[derive(Debug, Clone, serde::Serialize)]
/// Health status of a cached layout's artifacts.
pub struct LayoutHealth {
    pub layout_id: String,
    pub wasm_ok: bool,
    pub manifest_ok: bool,
    pub source_ok: bool,
}

impl std::fmt::Debug for LayoutDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayoutDb")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Checks if a pre-compiled WASM module exists for this layout ID.
///
/// The `{cache_dir}/{layout_id}.wasm` file is the sole source of truth. A file
/// that is empty or lacks the 8-byte `\0asm\x01\0\0\0` header (an interrupted
/// write, a legacy placeholder, or non-WASM junk) is not a hit.
#[tracing::instrument(level = "debug", skip_all)]
pub fn is_layout_cached(layout_id: &str, cache_dir: &Path) -> bool {
    if !is_valid_layout_id(layout_id) {
        return false;
    }
    let wasm_path = cache_dir.join(format!("{}.wasm", layout_id));
    matches!(wasm_magic_ok(&wasm_path), Ok(Some(true)))
}

/// Checks if a layout is cached, reusing an existing [`LayoutDb`] handle.
///
/// The database is now a thin view over `cache_dir`, so this delegates to
/// [`is_layout_cached`] and keeps `db` for API compatibility.
#[tracing::instrument(level = "debug", skip(_db))]
pub fn is_layout_cached_with_db(layout_id: &str, _db: &LayoutDb, cache_dir: &Path) -> bool {
    is_layout_cached(layout_id, cache_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anchor_heuristics() {
        assert!(is_potential_anchor("Invoice Number:"));
        assert!(is_potential_anchor("INVOICE"));
        assert!(is_potential_anchor("Total"));
        assert!(!is_potential_anchor("Acme Corp"));
        assert!(!is_potential_anchor("INV-2026-001"));
    }

    #[test]
    fn test_anchor_detector_custom_keywords() {
        let detector = AnchorDetector::with_keywords(vec!["vendor".into(), "po".into()]);
        assert!(detect_anchor(&detector, "Vendor Name"));
        assert!(detect_anchor(&detector, "PO Number:"));
        // Colon-suffixed strings always match (built-in heuristic)
        assert!(detect_anchor(&detector, "Shipping:"));
        // Default keyword "total" still active since keywords extend defaults
        assert!(detect_anchor(&detector, "Total"));
        // Word-boundary match: "po" as standalone keyword matches "PO" in "PO Number:"
        assert!(detect_anchor(&detector, "PO"));
        // "totality" no longer matches as substring — word-boundary required for single-word keywords
        assert!(!detect_anchor(&detector, "totality"));
    }

    #[test]
    fn test_compute_anchor_distances() {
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
        ];
        let distances = compute_anchor_distances(&spans);
        assert_eq!(distances.len(), 2);
        // INVOICE (x=100) → Invoice Number: (x=100): dx ≈ 0
        let (dx0, dy0) = distances[0];
        assert!((dx0 - 0.0).abs() < 1.0);
        assert!((dy0 + 52.5).abs() < 1.0);
    }

    #[test]
    fn test_layout_id_translation_invariance() {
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
        ];

        let hash1 = calculate_layout_id(&spans);

        for s in &mut spans {
            s.x0 += 100.0;
            s.x1 += 100.0;
            s.y0 -= 50.0;
            s.y1 -= 50.0;
        }

        let hash2 = calculate_layout_id(&spans);
        assert_eq!(hash1, hash2);
    }

    #[test]
    fn test_layout_id_fallback_distinguishes_equal_shape_content() {
        // Both documents have one span, identical geometry, and equal text
        // length; only the text differs. The fallback fingerprint must not
        // collide or they would share a cached extractor.
        let doc_a = vec![text_span("alpha", 50.0, 700.0)];
        let doc_b = vec![text_span("bravo", 50.0, 700.0)];

        let id_a = calculate_layout_id(&doc_a);
        let id_b = calculate_layout_id(&doc_b);

        assert!(is_valid_layout_id(&id_a));
        assert!(is_valid_layout_id(&id_b));
        assert_ne!(
            id_a, id_b,
            "different text must produce different layout ids"
        );
        assert_eq!(
            id_a,
            calculate_layout_id(&doc_a),
            "identical inputs must produce the same layout id"
        );
    }

    #[test]
    fn test_layout_id_fallback_empty_spans_is_stable() {
        let id_a = calculate_layout_id(&[]);
        let id_b = calculate_layout_id(&[]);
        assert_eq!(id_a, id_b);
        assert!(is_valid_layout_id(&id_a));
    }

    fn text_span(text: &str, x0: f32, y0: f32) -> TextSpan {
        TextSpan {
            text: text.to_string(),
            x0,
            y0,
            x1: x0 + 40.0,
            y1: y0 + 10.0,
            page: Some(1),
            font_size: 10.0,
            is_bold: false,
            is_italic: false,
        }
    }

    #[test]
    fn test_layout_db_store_and_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        assert_eq!(db.path(), dir.path());

        let layout_id = "a".repeat(64);
        let wasm_bytes = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]; // minimal wasm header

        assert!(db.lookup(&layout_id).unwrap().is_none());
        assert!(!db.contains(&layout_id).unwrap());

        db.store(&layout_id, &wasm_bytes).unwrap();
        assert_eq!(db.lookup(&layout_id).unwrap(), Some(wasm_bytes));
        assert!(db.contains(&layout_id).unwrap());
        assert!(dir.path().join(format!("{}.wasm", layout_id)).exists());

        let layouts = db.list_layouts();
        assert_eq!(layouts, vec![layout_id.clone()]);

        db.remove(&layout_id).unwrap();
        assert!(db.lookup(&layout_id).unwrap().is_none());
        assert!(!dir.path().join(format!("{}.wasm", layout_id)).exists());
    }

    #[test]
    fn test_list_layouts_filters_invalid_keys() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();

        let valid = "b".repeat(64);
        db.store(&valid, b"\0asm\x01\0\0\0").unwrap();

        // Non-canonical ids must never be joined into a path, so `store`
        // rejects them instead of writing `legacy-key.wasm` or `../etc/passwd`.
        let uppercase = "A".repeat(64);
        for bad in ["legacy-key", "../etc/passwd", uppercase.as_str()] {
            let err = db
                .store(bad, b"wasm")
                .expect_err("invalid id must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad}");
        }

        // A stray file that bypassed `store` must not be listed.
        std::fs::write(dir.path().join("not-an-id.wasm"), b"\0asm").unwrap();

        assert_eq!(db.list_layouts(), vec![valid]);
    }

    #[test]
    fn repair_layout_removes_corrupt_wasm() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        let layout_id = "f".repeat(64);
        let wasm_path = dir.path().join(format!("{}.wasm", layout_id));
        let artifact_dir = dir.path().join(&layout_id);
        // Legacy CLI placeholder, not a WASM module.
        std::fs::write(&wasm_path, b"cached").unwrap();
        std::fs::create_dir_all(&artifact_dir).unwrap();
        std::fs::write(artifact_dir.join("manifest.json"), b"{}").unwrap();

        let err = db.repair_layout(&layout_id).expect_err("placeholder");
        assert!(err.contains("WASM"), "{err}");
        assert!(!wasm_path.exists());
        assert!(!artifact_dir.exists());
    }

    #[test]
    fn repair_layout_errors_when_wasm_missing() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        let layout_id = "e".repeat(64);
        let artifact_dir = dir.path().join(&layout_id);
        std::fs::create_dir_all(&artifact_dir).unwrap();
        std::fs::write(artifact_dir.join("manifest.json"), b"{}").unwrap();

        let err = db.repair_layout(&layout_id).expect_err("missing wasm");
        assert!(err.contains("no WASM bytes"), "{err}");
        assert!(!artifact_dir.exists());
        assert!(!dir.path().join(format!("{}.wasm", layout_id)).exists());
    }

    #[test]
    fn open_does_not_create_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("does-not-exist");
        let db = LayoutDb::open(&nested).unwrap();

        assert!(!nested.exists(), "open must not create the cache directory");
        assert!(db.list_layouts().is_empty());
    }

    #[test]
    fn store_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        let layout_id = "c".repeat(64);

        db.store(&layout_id, b"\0asm\x01\0\0\0").unwrap();

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![format!("{}.wasm", layout_id)]);
    }

    #[test]
    fn concurrent_stores_are_safe() {
        let dir = tempfile::tempdir().unwrap();
        let ids: Vec<String> = (1..=8).map(|i| format!("{:064x}", i)).collect();
        let cache_dir = dir.path();

        std::thread::scope(|scope| {
            for id in &ids {
                scope.spawn(move || {
                    let db = LayoutDb::open(cache_dir).unwrap();
                    db.store(id, b"\0asm\x01\0\0\0").unwrap();
                });
            }
        });

        let db = LayoutDb::open(dir.path()).unwrap();
        for id in &ids {
            let bytes = db.lookup(id).unwrap().expect("stored module");
            assert!(bytes.starts_with(b"\0asm"), "{id}");
        }
        assert_eq!(db.list_layouts().len(), ids.len());
    }

    #[test]
    fn store_overwrites_existing_module() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        let layout_id = "1".repeat(64);

        db.store(&layout_id, b"\0asm\x01\0\0\0first").unwrap();
        db.store(&layout_id, b"\0asm\x01\0\0\0second").unwrap();

        assert_eq!(
            db.lookup(&layout_id).unwrap().as_deref(),
            Some(&b"\0asm\x01\0\0\0second"[..])
        );
        assert_eq!(db.list_layouts(), vec![layout_id]);
    }

    #[test]
    fn contended_stores_of_one_key_leave_a_single_valid_module() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "2".repeat(64);

        std::thread::scope(|scope| {
            for marker in 0..8u8 {
                let cache_dir = dir.path();
                let layout_id = layout_id.clone();
                scope.spawn(move || {
                    let mut bytes = b"\0asm\x01\0\0\0".to_vec();
                    bytes.push(marker);
                    LayoutDb::open(cache_dir)
                        .unwrap()
                        .store(&layout_id, &bytes)
                        .unwrap();
                });
            }
        });

        let db = LayoutDb::open(dir.path()).unwrap();
        let bytes = db.lookup(&layout_id).unwrap().expect("one winner");
        assert_eq!(&bytes[..8], b"\0asm\x01\0\0\0");
        assert_eq!(bytes.len(), 9, "a rename must publish a whole file");
        assert_eq!(db.list_layouts(), vec![layout_id]);
    }

    #[test]
    fn empty_file_is_a_cache_miss() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        let layout_id = "3".repeat(64);
        std::fs::write(dir.path().join(format!("{}.wasm", layout_id)), b"").unwrap();

        assert!(!db.contains(&layout_id).unwrap());
        assert!(db.lookup(&layout_id).unwrap().is_none());
        assert!(!is_layout_cached(&layout_id, dir.path()));
    }

    #[test]
    fn repair_layout_rejects_truncated_header() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        let layout_id = "4".repeat(64);
        let wasm_path = dir.path().join(format!("{}.wasm", layout_id));
        // Valid magic, missing version: the old 4-byte check called this healthy.
        std::fs::write(&wasm_path, b"\0asm").unwrap();

        let err = db.repair_layout(&layout_id).expect_err("truncated module");
        assert!(err.contains("not a WASM module"), "{err}");
        assert!(!wasm_path.exists());
    }

    #[test]
    fn list_layouts_ignores_directories_named_like_wasm() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        let layout_id = "5".repeat(64);
        std::fs::create_dir_all(dir.path().join(format!("{}.wasm", layout_id))).unwrap();

        assert!(db.list_layouts().is_empty());
    }

    #[test]
    fn test_is_layout_cached_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "a".repeat(64);
        let wasm_path = dir.path().join(format!("{}.wasm", layout_id));
        std::fs::write(&wasm_path, b"\0asm\x01\0\0\0").unwrap();

        assert!(is_layout_cached(&layout_id, dir.path()));

        std::fs::remove_file(&wasm_path).unwrap();
        assert!(!is_layout_cached(&layout_id, dir.path()));
    }

    #[test]
    fn non_wasm_file_is_not_a_cache_hit() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "a".repeat(64);
        let wasm_path = dir.path().join(format!("{}.wasm", layout_id));
        // Legacy CLI placeholder / junk: present and non-empty, but not a module.
        std::fs::write(&wasm_path, b"fake wasm").unwrap();

        assert!(!is_layout_cached(&layout_id, dir.path()));
        assert!(
            !LayoutDb::open(dir.path())
                .unwrap()
                .validate_layout(&layout_id)
                .wasm_ok
        );
    }

    #[test]
    fn test_is_layout_cached_with_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        let layout_id = "d".repeat(64);

        assert!(!is_layout_cached_with_db(&layout_id, &db, dir.path()));

        db.store(&layout_id, b"\0asm\x01\0\0\0").unwrap();
        assert!(is_layout_cached_with_db(&layout_id, &db, dir.path()));
    }

    #[test]
    fn invalid_layout_ids_rejected() {
        assert!(is_valid_layout_id(&"a".repeat(64)));
        assert!(!is_valid_layout_id("short"));
        assert!(!is_valid_layout_id(&"A".repeat(64))); // uppercase is not canonical
        assert!(!is_valid_layout_id("../etc/passwd"));
        assert!(!is_valid_layout_id(&"g".repeat(64)));
        assert!(!is_layout_cached("../evil", std::path::Path::new(".")));

        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        for bad in ["short", "../etc/passwd", "legacy-key"] {
            for err in [
                db.lookup(bad).unwrap_err(),
                db.contains(bad).unwrap_err(),
                db.store(bad, b"wasm").unwrap_err(),
                db.remove(bad).unwrap_err(),
            ] {
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad}");
            }
        }
    }
}
