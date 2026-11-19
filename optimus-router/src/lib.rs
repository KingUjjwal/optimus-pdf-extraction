use optimus_core::TextSpan;
use serde::{Deserialize, Serialize};
use std::fs;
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
#[tracing::instrument(skip_all)]
pub fn is_potential_anchor(text: &str) -> bool {
    detect_anchor(default_detector(), text)
}

/// Detects anchors using a custom detector configuration.
#[tracing::instrument(skip_all)]
pub fn detect_anchor(detector: &AnchorDetector, text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    // 1. Ends with a colon (e.g. "Invoice Number:")
    if trimmed.ends_with(':') {
        return true;
    }

    // 2. Entirely uppercase (e.g. "INVOICE") - must not contain digits to exclude dynamic codes
    let has_letters = trimmed.chars().any(|c| c.is_alphabetic());
    let all_upper = trimmed
        .chars()
        .all(|c| !c.is_alphabetic() || c.is_uppercase());
    let has_digits = trimmed.chars().any(|c| c.is_numeric());
    if has_letters && all_upper && !has_digits {
        return true;
    }

    // 3. Regex Patterns
    for pattern in &detector.custom_patterns {
        if pattern.is_match(trimmed) {
            return true;
        }
    }

    // 4. Common headers (word-boundary case-insensitive check). Uses the
    // detector's precomputed lowercase keywords to avoid per-call allocation.
    let lower = trimmed.to_lowercase();
    for (full, words) in &detector.prepared_keywords {
        if words.len() == 1 {
            if lower.split_whitespace().any(|w| w == words[0]) {
                return true;
            }
        } else if lower.contains(full.as_str()) {
            return true;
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

/// Computes the relative distance vector (dx, dy) between top N anchors.
/// This is the layout-invariant fingerprint used by calculate_layout_id.
#[tracing::instrument(skip_all)]
pub fn compute_anchor_distances(spans: &[TextSpan]) -> Vec<(f32, f32)> {
    let anchors = extract_anchors(spans);
    let top_anchors = if anchors.len() > MAX_ANCHORS {
        &anchors[..MAX_ANCHORS]
    } else {
        &anchors[..]
    };
    distances_from_anchors(top_anchors)
}

/// Generates a cryptographic BLAKE3 Layout_ID hash representing the document layout.
/// Computes the invariant relative distance (dx, dy) vector between the top N static anchors.
#[tracing::instrument(level = "debug", skip_all, fields(span_count = spans.len()))]
pub fn calculate_layout_id(spans: &[TextSpan]) -> String {
    // Extract anchors exactly once; the distance vector is derived from these
    // (previously this function extracted anchors three times).
    let anchors = extract_anchors(spans);
    let top_anchors = if anchors.len() > MAX_ANCHORS {
        &anchors[..MAX_ANCHORS]
    } else {
        &anchors[..]
    };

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

    let distances = distances_from_anchors(top_anchors);
    let mut hasher = blake3::Hasher::new();
    for (dx, dy) in &distances {
        let vector_str = format!("{:.2},{:.2};", dx, dy);
        hasher.update(vector_str.as_bytes());
    }

    hasher.finalize().to_hex().to_string()
}

/// Persistent layout database backed by sled.
/// Maps layout_id → compiled WASM bytes.
pub struct LayoutDb {
    db: sled::Db,
    path: PathBuf,
}

impl LayoutDb {
    #[tracing::instrument(skip_all)]
    pub fn open(path: &Path) -> Result<Self, sled::Error> {
        let db = sled::open(path)?;
        Ok(Self {
            db,
            path: path.to_path_buf(),
        })
    }

    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn lookup(&self, layout_id: &str) -> Result<Option<Vec<u8>>, sled::Error> {
        self.db
            .get(layout_id.as_bytes())
            .map(|v| v.map(|iv| iv.to_vec()))
    }

    /// Stores compiled WASM bytes under `layout_id`.
    ///
    /// Callers must pass a canonical layout id (`is_valid_layout_id`) — e.g. the
    /// output of [`calculate_layout_id`]. Layout ids are joined into filesystem
    /// paths by [`is_layout_cached`], [`LayoutDb::validate_layout`] and
    /// [`LayoutDb::repair_layout`]; storing arbitrary keys (e.g. `../../evil`)
    /// would poison the cache, even though `lookup`/`remove` stay permissive
    /// for legacy rows.
    #[tracing::instrument(skip(self, wasm_bytes), fields(layout_id = %layout_id))]
    pub fn store(&self, layout_id: &str, wasm_bytes: &[u8]) -> Result<(), sled::Error> {
        self.db.insert(layout_id.as_bytes(), wasm_bytes)?;
        self.db.flush()?;
        Ok(())
    }

    /// Existence check that does not copy the (potentially large) WASM blob out
    /// of sled, unlike `lookup`.
    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn contains(&self, layout_id: &str) -> Result<bool, sled::Error> {
        self.db.contains_key(layout_id.as_bytes())
    }

    /// Lists cached layout ids.
    ///
    /// Rows whose key is not a canonical 64-char lowercase hex id are filtered
    /// out: callers join these strings into `cache_dir` paths, so a legacy or
    /// corrupted key must never escape as a path component.
    #[tracing::instrument(skip(self))]
    pub fn list_layouts(&self) -> Vec<String> {
        self.db
            .iter()
            .filter_map(|r| r.ok())
            .filter_map(|(k, _)| std::str::from_utf8(&k).ok().map(str::to_owned))
            .filter(|k| is_valid_layout_id(k))
            .collect()
    }

    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn remove(&self, layout_id: &str) -> Result<(), sled::Error> {
        self.db.remove(layout_id.as_bytes())?;
        self.db.flush()?;
        Ok(())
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
                sled_ok: false,
            };
        }
        let wasm_path = self.path.join(format!("{}.wasm", layout_id));
        let manifest_path = self.path.join(layout_id).join("manifest.json");
        let source_path = self.path.join(layout_id).join("source.rs");

        // `metadata()` success already implies existence; the extra `exists()`
        // was a redundant (and racy) syscall.
        let wasm_ok = fs::metadata(&wasm_path)
            .map(|m| m.len() > 0)
            .unwrap_or(false);
        let manifest_ok = manifest_path.exists();
        let source_ok = source_path.exists();
        let sled_ok = self.contains(layout_id).unwrap_or(false);

        LayoutHealth {
            layout_id: layout_id.to_string(),
            wasm_ok,
            manifest_ok,
            source_ok,
            sled_ok,
        }
    }

    #[tracing::instrument(skip(self), fields(layout_id = %layout_id))]
    pub fn repair_layout(&self, layout_id: &str) -> Result<(), String> {
        // Validate before joining into a path — `repair_layout` can remove the
        // artifact directory on the failure path.
        if !is_valid_layout_id(layout_id) {
            return Err(format!("invalid layout id: {}", layout_id));
        }
        let health = self.validate_layout(layout_id);
        let wasm_path = self.path.join(format!("{}.wasm", layout_id));
        let artifact_dir = self.path.join(layout_id);
        fs::create_dir_all(&artifact_dir)
            .map_err(|e| format!("create {:?}: {}", artifact_dir, e))?;

        if !health.wasm_ok && health.sled_ok {
            // Do not silently report success when the repair itself failed.
            return match self.lookup(layout_id) {
                Ok(Some(bytes)) if bytes.starts_with(b"\0asm") => fs::write(&wasm_path, &bytes)
                    .map_err(|e| format!("write {:?}: {}", wasm_path, e)),
                Ok(Some(_)) => {
                    // Older CLI builds stored the literal `"cached"` marker.
                    // Writing it to disk would create a corrupt module; drop the
                    // entry so the next extraction recompiles.
                    let _ = self.remove(layout_id);
                    Err(format!(
                        "cannot repair {}: sled bytes are not a WASM module",
                        layout_id
                    ))
                }
                Ok(None) => Err(format!(
                    "cannot repair {}: sled reports cached but no bytes",
                    layout_id
                )),
                Err(e) => Err(format!(
                    "cannot repair {}: sled lookup failed: {}",
                    layout_id, e
                )),
            };
        }

        if !health.sled_ok && health.wasm_ok {
            let bytes = fs::read(&wasm_path).map_err(|e| format!("read {:?}: {}", wasm_path, e))?;
            return self
                .store(layout_id, &bytes)
                .map_err(|e| format!("store {}: {}", layout_id, e));
        }

        if !health.wasm_ok && !health.sled_ok {
            let _ = fs::remove_dir_all(&artifact_dir);
            let _ = self.remove(layout_id);
            return Err(format!("Cannot repair {}: no WASM bytes found", layout_id));
        }

        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize)]
/// Health status of a cached layout's artifacts.
pub struct LayoutHealth {
    pub layout_id: String,
    pub wasm_ok: bool,
    pub manifest_ok: bool,
    pub source_ok: bool,
    pub sled_ok: bool,
}

impl std::fmt::Debug for LayoutDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayoutDb")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Checks if a pre-compiled WASM module exists for this layout ID.
/// Tries file-based lookup first (fast, no sled overhead), then sled LayoutDb.
#[tracing::instrument(level = "debug", skip_all)]
pub fn is_layout_cached(layout_id: &str, cache_dir: &Path) -> bool {
    if !is_valid_layout_id(layout_id) {
        return false;
    }
    let wasm_path = cache_dir.join(format!("{}.wasm", layout_id));
    // A truncated/0-byte artifact (e.g. an interrupted write) is not a hit.
    if fs::metadata(&wasm_path)
        .map(|m| m.len() > 0)
        .unwrap_or(false)
    {
        return true;
    }
    if let Ok(db) = LayoutDb::open(cache_dir) {
        if db.contains(layout_id).unwrap_or(false) {
            return true;
        }
    }
    false
}

/// Checks if a layout is cached using an existing LayoutDb reference (avoids reopening sled).
#[tracing::instrument(level = "debug", skip(db))]
pub fn is_layout_cached_with_db(layout_id: &str, db: &LayoutDb, cache_dir: &Path) -> bool {
    if !is_valid_layout_id(layout_id) {
        return false;
    }
    if db.contains(layout_id).unwrap_or(false) {
        return true;
    }
    let wasm_path = cache_dir.join(format!("{}.wasm", layout_id));
    fs::metadata(&wasm_path)
        .map(|m| m.len() > 0)
        .unwrap_or(false)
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

        let layout_id = "a".repeat(64);
        let wasm_bytes = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]; // minimal wasm header

        assert!(db.lookup(&layout_id).unwrap().is_none());

        db.store(&layout_id, &wasm_bytes).unwrap();
        let retrieved = db.lookup(&layout_id).unwrap();
        assert_eq!(retrieved, Some(wasm_bytes.clone()));

        let layouts = db.list_layouts();
        assert_eq!(layouts, vec![layout_id.clone()]);

        db.remove(&layout_id).unwrap();
        assert!(db.lookup(&layout_id).unwrap().is_none());
    }

    #[test]
    fn test_list_layouts_filters_invalid_keys() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();

        let valid = "b".repeat(64);
        db.store(&valid, b"wasm").unwrap();
        // Legacy / hostile rows stored directly must not be listed: callers
        // join these strings into filesystem paths.
        db.store("legacy-key", b"wasm").unwrap();
        db.store("../etc/passwd", b"wasm").unwrap();
        db.store(&"A".repeat(64), b"wasm").unwrap(); // uppercase is not canonical

        assert_eq!(db.list_layouts(), vec![valid]);
        // Lookup remains permissive for the legacy row.
        assert!(db.lookup("legacy-key").unwrap().is_some());
    }

    #[test]
    fn repair_layout_rejects_non_wasm_sled_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let db = LayoutDb::open(dir.path()).unwrap();
        let layout_id = "f".repeat(64);
        // Legacy CLI placeholder, not a WASM module.
        db.store(&layout_id, b"cached").unwrap();

        let err = db.repair_layout(&layout_id).expect_err("placeholder");
        assert!(err.contains("not a WASM module"), "{err}");
        assert!(!dir.path().join(format!("{}.wasm", layout_id)).exists());
        assert!(
            db.lookup(&layout_id).unwrap().is_none(),
            "corrupt entry should be removed so the next run recompiles"
        );
    }

    #[test]
    fn test_is_layout_cached_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "a".repeat(64);
        let wasm_path = dir.path().join(format!("{}.wasm", layout_id));
        std::fs::write(&wasm_path, b"fake wasm").unwrap();

        assert!(is_layout_cached(&layout_id, dir.path()));

        std::fs::remove_file(&wasm_path).unwrap();
        assert!(!is_layout_cached(&layout_id, dir.path()));
    }

    #[test]
    fn invalid_layout_ids_rejected() {
        assert!(is_valid_layout_id(&"a".repeat(64)));
        assert!(!is_valid_layout_id("short"));
        assert!(!is_valid_layout_id(&"A".repeat(64))); // uppercase is not canonical
        assert!(!is_valid_layout_id("../etc/passwd"));
        assert!(!is_valid_layout_id(&"g".repeat(64)));
        assert!(!is_layout_cached("../evil", std::path::Path::new(".")));
    }
}
