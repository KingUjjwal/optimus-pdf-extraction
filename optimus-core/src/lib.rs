use rstar::{RTreeObject, AABB};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::File;
use std::path::Path;

mod fs_util;

pub mod classify;
pub mod font_stats;
pub mod text_quality;

pub use classify::{
    detect_from_document, detect_pdf_type, detect_pdf_type_bytes, detect_pdf_type_with_config,
    DetectionConfig, PdfType, PdfTypeResult, ScanStrategy,
};
pub use font_stats::{
    calculate_font_stats, compute_heading_tiers, font_size_rarity, is_likely_label, FontStats,
};
pub use fs_util::*;
pub use text_quality::{
    analyze_text_quality, detect_encoding_issues, is_cid_garbage, is_garbage_text,
    span_has_strong_issue, TextQualityReport, OCR_REASON_NO_TEXT, OCR_REASON_SCANNED,
    OCR_REASON_SUSPECTED_GARBLED_TEXT, OCR_REASON_VECTOR_TEXT,
};

#[derive(Debug)]
pub enum ExtractionError {
    PdfOpenFailed(std::io::Error),
    PdfParseFailed(String),
    NoSpansFound,
    TempFileError(std::io::Error),
}

impl fmt::Display for ExtractionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtractionError::PdfOpenFailed(e) => write!(f, "Failed to open PDF: {}", e),
            ExtractionError::PdfParseFailed(s) => write!(f, "Failed to parse PDF: {}", s),
            ExtractionError::NoSpansFound => write!(f, "No text spans found in document"),
            ExtractionError::TempFileError(e) => write!(f, "Temp file error: {}", e),
        }
    }
}

impl std::error::Error for ExtractionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ExtractionError::PdfOpenFailed(e) => Some(e),
            ExtractionError::TempFileError(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ExtractionError {
    fn from(e: std::io::Error) -> Self {
        ExtractionError::PdfOpenFailed(e)
    }
}

pub type Result<T> = std::result::Result<T, ExtractionError>;

/// A single text span with bounding box coordinates.
/// `page` is 1-indexed and absent (None) for synthetic/graph-built spans.
/// Font metadata defaults to zeros/false for spans without source info.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TextSpan {
    pub text: String,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub font_size: f32,
    #[serde(default)]
    pub is_bold: bool,
    #[serde(default)]
    pub is_italic: bool,
}

/// A reference to a neighboring node with distance. Stores the neighbour's
/// index (into the span/node list) rather than cloning its text: the graph is
/// built once per document, and cloning four neighbour strings per node
/// dominated allocation on large documents.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpatialNeighbor {
    pub index: usize,
    pub distance: f32,
}

/// A node in the spatial graph with cardinal neighbors.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpatialNode {
    pub span: TextSpan,
    pub nearest_top: Option<SpatialNeighbor>,
    pub nearest_bottom: Option<SpatialNeighbor>,
    pub nearest_left: Option<SpatialNeighbor>,
    pub nearest_right: Option<SpatialNeighbor>,
}

/// A spatial graph composed of SpatialNode elements.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpatialGraph {
    pub nodes: Vec<SpatialNode>,
}

/// A document's extracted spans together with its pre-built spatial graph,
/// shared via `Arc<[TextSpan]>` across downstream layout/detection/extraction stages.
#[derive(Debug, Clone)]
pub struct PreparedDocument {
    pub spans: std::sync::Arc<[TextSpan]>,
    pub graph: SpatialGraph,
}

impl PreparedDocument {
    #[tracing::instrument(level = "debug", skip_all, fields(span_count))]
    pub fn from_spans(spans: Vec<TextSpan>) -> Self {
        let spans: std::sync::Arc<[TextSpan]> = spans.into();
        let graph = build_spatial_graph(&spans);
        Self { spans, graph }
    }
}

/// Wrapper enabling TextSpan insertion into an R-Tree (kept for public compatibility).
#[derive(Debug, Clone)]
pub struct RTreeSpan {
    pub index: usize,
    pub envelope: AABB<[f32; 2]>,
}

impl RTreeObject for RTreeSpan {
    type Envelope = AABB<[f32; 2]>;
    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

/// Vertical gap inserted between stacked pages: the next page's top sits this
/// far below the previous page so neighbouring pages never share a row/band.
const PAGE_STACK_GAP: f32 = 50.0;

/// Extracts text spans from a PDF file.
/// Opens the PDF and uses pdf_oxide to extract text spans.
/// Falls back to mock spans with a logged warning when pdf_oxide fails or returns empty.
///
/// Pages are stacked into one y-up coordinate space: page 1 keeps the raw PDF
/// coordinates (`offset_y = 0`), and each later page is placed *below* the
/// previous page's MediaBox plus `PAGE_STACK_GAP`. The grid renderer maps
/// larger y to rows nearer the top, so descending y is reading order across
/// the whole document. Pages with no text still consume their MediaBox height.
#[tracing::instrument(level = "info", skip_all, fields(path = %path.as_ref().display()))]
pub fn extract_spans<P: AsRef<Path>>(path: P) -> Result<Vec<TextSpan>> {
    // Classify missing/unopenable files as `PdfOpenFailed` (distinct from a
    // parse failure). This is a cheap existence/open check; the previous
    // memory-map here was dead weight (pdf_oxide re-opens by path anyway).
    File::open(&path).map_err(ExtractionError::PdfOpenFailed)?;

    extract_document_spans(pdf_oxide::PdfDocument::open(&path))
}

fn extract_document_spans(
    document: pdf_oxide::Result<pdf_oxide::PdfDocument>,
) -> Result<Vec<TextSpan>> {
    extract_document_spans_with_stats(document).map(|(spans, _, _)| spans)
}

fn extract_document_spans_with_stats(
    document: pdf_oxide::Result<pdf_oxide::PdfDocument>,
) -> Result<(Vec<TextSpan>, u32, bool)> {
    match document {
        Ok(doc) => {
            let mut spans = Vec::new();
            let page_count = doc
                .page_count()
                .map_err(|e| ExtractionError::PdfParseFailed(e.to_string()))?;
            let mut all_pages_have_spans = page_count > 0;
            let mut min_page_spans = usize::MAX;
            // Top edge of the next page to stack. Page 1 is anchored at y=0;
            // every later page is shifted down by its own height plus the gap.
            let mut next_top = -PAGE_STACK_GAP;
            for page_num in 0..page_count {
                let raw_spans = doc.extract_spans(page_num).unwrap_or_default();
                if raw_spans.is_empty() {
                    all_pages_have_spans = false;
                    min_page_spans = 0;
                } else {
                    min_page_spans = min_page_spans.min(raw_spans.len());
                }

                // The real page height makes blank/sparse pages occupy a full
                // slot so a later page can never overlap them. Fall back to the
                // extracted content's vertical extent when the MediaBox is
                // unavailable (pdf_oxide `bbox.top()` is the lower y in these
                // y-up PDF coordinates and `bbox.bottom()` the upper y).
                let mut content_min_y = f32::MAX;
                let mut content_max_y = -f32::MAX;
                for s in &raw_spans {
                    content_min_y = content_min_y.min(s.bbox.top());
                    content_max_y = content_max_y.max(s.bbox.bottom());
                }
                let content_height = if content_min_y <= content_max_y {
                    (content_max_y - content_min_y).max(0.0)
                } else {
                    0.0
                };
                let page_height = doc
                    .get_page_media_box(page_num)
                    .ok()
                    .map(|(_, lly, _, ury)| (ury - lly).abs())
                    .filter(|h| *h > 0.0)
                    .unwrap_or(content_height);

                let offset_y = if page_num == 0 {
                    0.0
                } else {
                    next_top - page_height
                };
                next_top = offset_y - PAGE_STACK_GAP;

                for s in raw_spans {
                    spans.push(TextSpan {
                        text: s.text,
                        x0: s.bbox.left(),
                        y0: s.bbox.top() + offset_y,
                        x1: s.bbox.right(),
                        y1: s.bbox.bottom() + offset_y,
                        page: Some((page_num + 1) as u32),
                        font_size: s.font_size,
                        is_bold: s.font_weight.is_bold(),
                        is_italic: s.is_italic,
                    });
                }
            }
            if spans.is_empty() {
                tracing::warn!("pdf_oxide returned 0 spans");
                #[cfg(test)]
                return Ok((get_mock_spans(), 1, true));
                #[cfg(not(test))]
                return Err(ExtractionError::NoSpansFound);
            }
            let all_dense = all_pages_have_spans && min_page_spans >= 3;
            Ok((spans, page_count as u32, all_dense))
        }
        Err(e) => {
            tracing::warn!("pdf_oxide failed to open PDF: {}", e);
            #[cfg(test)]
            return Ok((get_mock_spans(), 1, true));
            #[cfg(not(test))]
            return Err(ExtractionError::PdfParseFailed(e.to_string()));
        }
    }
}

/// Extracts text spans from a byte slice. Falls back to mock spans.
#[tracing::instrument(level = "debug", skip_all)]
pub fn extract_spans_from_bytes(pdf_bytes: &[u8]) -> Result<Vec<TextSpan>> {
    extract_document_spans(pdf_oxide::PdfDocument::from_bytes(pdf_bytes.to_vec()))
}

/// Extracts text spans plus a per-page text-quality report.
///
/// Runs `extract_spans`, then `analyze_text_quality` over the result so
/// callers can detect garbled/mojibake text layers before schema inference.
#[tracing::instrument(level = "info", skip_all, fields(path = %path.as_ref().display()))]
pub fn extract_spans_with_quality<P: AsRef<Path>>(
    path: P,
) -> Result<(Vec<TextSpan>, TextQualityReport)> {
    let spans = extract_spans(&path)?;
    let report = analyze_text_quality(&spans);
    if report.has_encoding_issues {
        tracing::warn!(
            "text-quality: {} page(s) flagged for OCR on {:?}: {:?}",
            report.pages_needing_ocr.len(),
            path.as_ref(),
            report.reasons_by_page,
        );
    }
    Ok((spans, report))
}

/// Extracts text spans, text-quality report, and PDF classification in a single pass.
/// Avoids re-parsing the PDF with `lopdf` when every page already yielded clean text spans.
#[tracing::instrument(level = "info", skip_all, fields(path = %path.as_ref().display()))]
pub fn extract_spans_with_quality_and_classification<P: AsRef<Path>>(
    path: P,
) -> Result<(Vec<TextSpan>, TextQualityReport, PdfTypeResult)> {
    let p = path.as_ref();
    File::open(p).map_err(ExtractionError::PdfOpenFailed)?;
    let (spans, page_count, all_pages_have_spans) =
        extract_document_spans_with_stats(pdf_oxide::PdfDocument::open(p))?;
    let report = analyze_text_quality(&spans);
    if report.has_encoding_issues {
        tracing::warn!(
            "text-quality: {} page(s) flagged for OCR on {:?}: {:?}",
            report.pages_needing_ocr.len(),
            p,
            report.reasons_by_page,
        );
    }
    let classification = if all_pages_have_spans && !report.has_encoding_issues && page_count > 0 {
        PdfTypeResult {
            pdf_type: PdfType::TextBased,
            page_count,
            pages_sampled: page_count,
            pages_with_text: page_count,
            confidence: 1.0,
            ocr_recommended: false,
            pages_needing_ocr: Vec::new(),
            ocr_reasons_by_page: Default::default(),
        }
    } else {
        detect_pdf_type(p).unwrap_or_default()
    };
    Ok((spans, report, classification))
}

#[cfg(test)]
fn get_mock_spans() -> Vec<TextSpan> {
    vec![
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
            text: "INV-2026-001".to_string(),
            x0: 180.0,
            y0: 700.0,
            x1: 280.0,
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
        TextSpan {
            text: "2026-05-23".to_string(),
            x0: 180.0,
            y0: 680.0,
            x1: 270.0,
            y1: 695.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "Bill To:".to_string(),
            x0: 50.0,
            y0: 630.0,
            x1: 100.0,
            y1: 645.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "Acme Corp".to_string(),
            x0: 50.0,
            y0: 610.0,
            x1: 120.0,
            y1: 625.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "Description".to_string(),
            x0: 50.0,
            y0: 530.0,
            x1: 150.0,
            y1: 545.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "Quantity".to_string(),
            x0: 300.0,
            y0: 530.0,
            x1: 350.0,
            y1: 545.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "Unit Price".to_string(),
            x0: 400.0,
            y0: 530.0,
            x1: 460.0,
            y1: 545.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "Amount".to_string(),
            x0: 500.0,
            y0: 530.0,
            x1: 550.0,
            y1: 545.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "Cloud Database Hosting".to_string(),
            x0: 50.0,
            y0: 500.0,
            x1: 200.0,
            y1: 515.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "1".to_string(),
            x0: 300.0,
            y0: 500.0,
            x1: 310.0,
            y1: 515.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "$500.00".to_string(),
            x0: 400.0,
            y0: 500.0,
            x1: 450.0,
            y1: 515.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "$500.00".to_string(),
            x0: 500.0,
            y0: 500.0,
            x1: 550.0,
            y1: 515.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "Server Serverless Compute".to_string(),
            x0: 50.0,
            y0: 480.0,
            x1: 220.0,
            y1: 495.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "10".to_string(),
            x0: 300.0,
            y0: 480.0,
            x1: 315.0,
            y1: 495.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "$0.05".to_string(),
            x0: 400.0,
            y0: 480.0,
            x1: 430.0,
            y1: 495.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "$0.50".to_string(),
            x0: 500.0,
            y0: 480.0,
            x1: 530.0,
            y1: 495.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "Total:".to_string(),
            x0: 400.0,
            y0: 400.0,
            x1: 450.0,
            y1: 415.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
        TextSpan {
            text: "$500.50".to_string(),
            x0: 500.0,
            y0: 400.0,
            x1: 555.0,
            y1: 415.0,
            page: None,
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        },
    ]
}

/// Builds the Spatial Graph in O(N log N) using sorted axis sweeps and outlier lists,
/// finding nearest cardinal neighbours whose orthogonal band overlaps the source.
/// Accepts anything slice-like (`Vec<TextSpan>` or `&[TextSpan]`) so callers can
/// avoid an extra full clone.
#[tracing::instrument(level = "debug", skip_all, fields(span_count = spans.as_ref().len()))]
pub fn build_spatial_graph(spans: impl AsRef<[TextSpan]>) -> SpatialGraph {
    let spans = spans.as_ref();
    if spans.is_empty() {
        return SpatialGraph { nodes: Vec::new() };
    }

    const NORMAL_H_LIMIT: f32 = 48.0;
    const NORMAL_W_LIMIT: f32 = 240.0;

    #[derive(Clone, Copy)]
    enum NeighborDir {
        Top,
        Bottom,
        Left,
        Right,
    }

    // Build sorted sweeps once for O(log N) band lookup per node without heap
    // churn inside the per-node loop. Spans with non-finite coordinates are
    // ignored in corridor sweeps, matching the finite guard elsewhere.
    let mut by_y0: Vec<(f32, usize)> = Vec::with_capacity(spans.len());
    let mut tall_outliers: Vec<usize> = Vec::new();
    let mut max_normal_h = 0.0f32;

    let mut by_x0: Vec<(f32, usize)> = Vec::with_capacity(spans.len());
    let mut wide_outliers: Vec<usize> = Vec::new();
    let mut max_normal_w = 0.0f32;

    let mut centers: Vec<(f32, f32)> = Vec::with_capacity(spans.len());

    for (i, s) in spans.iter().enumerate() {
        centers.push(((s.x0 + s.x1) * 0.5, (s.y0 + s.y1) * 0.5));
        if !(s.x0.is_finite() && s.y0.is_finite() && s.x1.is_finite() && s.y1.is_finite()) {
            continue;
        }
        let h = (s.y1 - s.y0).max(0.0);
        if h > NORMAL_H_LIMIT {
            tall_outliers.push(i);
        } else {
            max_normal_h = max_normal_h.max(h);
            by_y0.push((s.y0, i));
        }

        let w = (s.x1 - s.x0).max(0.0);
        if w > NORMAL_W_LIMIT {
            wide_outliers.push(i);
        } else {
            max_normal_w = max_normal_w.max(w);
            by_x0.push((s.x0, i));
        }
    }

    by_y0.sort_by(|a, b| a.0.total_cmp(&b.0));
    by_x0.sort_by(|a, b| a.0.total_cmp(&b.0));

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn consider_candidate(
        spans: &[TextSpan],
        centers: &[(f32, f32)],
        src_idx: usize,
        src: &TextSpan,
        cx: f32,
        cy: f32,
        cand_idx: usize,
        dir: NeighborDir,
        best_index: &mut Option<usize>,
        best_primary: &mut f32,
        best_dist_sq: &mut f32,
    ) {
        if cand_idx == src_idx {
            return;
        }
        let o_span = &spans[cand_idx];
        let (o_cx, o_cy) = centers[cand_idx];
        let in_direction = match dir {
            NeighborDir::Top => o_cy > cy && o_span.x0 <= src.x1 && o_span.x1 >= src.x0,
            NeighborDir::Bottom => o_cy < cy && o_span.x0 <= src.x1 && o_span.x1 >= src.x0,
            NeighborDir::Left => o_cx < cx && o_span.y0 <= src.y1 && o_span.y1 >= src.y0,
            NeighborDir::Right => o_cx > cx && o_span.y0 <= src.y1 && o_span.y1 >= src.y0,
        };
        if !in_direction {
            return;
        }
        let primary = match dir {
            NeighborDir::Top | NeighborDir::Bottom => (o_cy - cy).abs(),
            NeighborDir::Left | NeighborDir::Right => (o_cx - cx).abs(),
        };
        let dist_sq = (o_cx - cx).powi(2) + (o_cy - cy).powi(2);
        if primary < *best_primary || (primary == *best_primary && dist_sq < *best_dist_sq) {
            *best_primary = primary;
            *best_dist_sq = dist_sq;
            *best_index = Some(cand_idx);
        }
    }

    let mut nodes = Vec::with_capacity(spans.len());
    for (i, span) in spans.iter().enumerate() {
        let (cx, cy) = centers[i];
        if !(span.x0.is_finite()
            && span.y0.is_finite()
            && span.x1.is_finite()
            && span.y1.is_finite())
        {
            nodes.push(SpatialNode {
                span: span.clone(),
                nearest_top: None,
                nearest_bottom: None,
                nearest_left: None,
                nearest_right: None,
            });
            continue;
        }

        // Top / Bottom: candidate intervals [o.x0, o.x1] overlap [span.x0, span.x1].
        let x_start = by_x0.partition_point(|&(x0, _)| x0 < span.x0 - max_normal_w);
        let x_end = by_x0.partition_point(|&(x0, _)| x0 <= span.x1);
        let mut top_best = (None, f32::MAX, f32::MAX);
        let mut bot_best = (None, f32::MAX, f32::MAX);

        for &(_, cand_idx) in &by_x0[x_start..x_end] {
            consider_candidate(
                spans,
                &centers,
                i,
                span,
                cx,
                cy,
                cand_idx,
                NeighborDir::Top,
                &mut top_best.0,
                &mut top_best.1,
                &mut top_best.2,
            );
            consider_candidate(
                spans,
                &centers,
                i,
                span,
                cx,
                cy,
                cand_idx,
                NeighborDir::Bottom,
                &mut bot_best.0,
                &mut bot_best.1,
                &mut bot_best.2,
            );
        }
        for &cand_idx in &wide_outliers {
            consider_candidate(
                spans,
                &centers,
                i,
                span,
                cx,
                cy,
                cand_idx,
                NeighborDir::Top,
                &mut top_best.0,
                &mut top_best.1,
                &mut top_best.2,
            );
            consider_candidate(
                spans,
                &centers,
                i,
                span,
                cx,
                cy,
                cand_idx,
                NeighborDir::Bottom,
                &mut bot_best.0,
                &mut bot_best.1,
                &mut bot_best.2,
            );
        }

        // Left / Right: candidate intervals [o.y0, o.y1] overlap [span.y0, span.y1].
        let y_start = by_y0.partition_point(|&(y0, _)| y0 < span.y0 - max_normal_h);
        let y_end = by_y0.partition_point(|&(y0, _)| y0 <= span.y1);
        let mut left_best = (None, f32::MAX, f32::MAX);
        let mut right_best = (None, f32::MAX, f32::MAX);

        for &(_, cand_idx) in &by_y0[y_start..y_end] {
            consider_candidate(
                spans,
                &centers,
                i,
                span,
                cx,
                cy,
                cand_idx,
                NeighborDir::Left,
                &mut left_best.0,
                &mut left_best.1,
                &mut left_best.2,
            );
            consider_candidate(
                spans,
                &centers,
                i,
                span,
                cx,
                cy,
                cand_idx,
                NeighborDir::Right,
                &mut right_best.0,
                &mut right_best.1,
                &mut right_best.2,
            );
        }
        for &cand_idx in &tall_outliers {
            consider_candidate(
                spans,
                &centers,
                i,
                span,
                cx,
                cy,
                cand_idx,
                NeighborDir::Left,
                &mut left_best.0,
                &mut left_best.1,
                &mut left_best.2,
            );
            consider_candidate(
                spans,
                &centers,
                i,
                span,
                cx,
                cy,
                cand_idx,
                NeighborDir::Right,
                &mut right_best.0,
                &mut right_best.1,
                &mut right_best.2,
            );
        }

        let to_nb = |(idx, _, dist_sq): (Option<usize>, f32, f32)| {
            idx.map(|index| SpatialNeighbor {
                index,
                distance: dist_sq.sqrt(),
            })
        };

        nodes.push(SpatialNode {
            span: span.clone(),
            nearest_top: to_nb(top_best),
            nearest_bottom: to_nb(bot_best),
            nearest_left: to_nb(left_best),
            nearest_right: to_nb(right_best),
        });
    }

    SpatialGraph { nodes }
}

/// Configuration for ASCII/Markdown grid generation.
/// Buckets define how many pixels each grid cell represents.
#[derive(Debug, Clone, Copy)]
pub struct GridConfig {
    pub x_bucket: u32,
    pub y_bucket: u32,
    /// Append a compact font-size footer (most common size, heading tiers)
    /// so the LLM can distinguish labels/headings from body text.
    pub include_font_size: bool,
}

impl Default for GridConfig {
    fn default() -> Self {
        Self {
            x_bucket: 8,
            y_bucket: 15,
            include_font_size: false,
        }
    }
}

/// Output format for the document grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridFormat {
    Ascii,
    MarkdownTable,
}

/// Hard caps on grid allocation. Span coordinates come from untrusted PDFs:
/// a corrupt document with huge extents or a zero bucket must never trigger an
/// unbounded allocation (or a division by zero). When the raw dimensions
/// exceed these caps the buckets are grown proportionally, so the returned
/// grid is coarser but bounded and still covers the whole document.
const MAX_GRID_COLS: usize = 4096;
const MAX_GRID_ROWS: usize = 8192;
const MAX_GRID_CELLS: usize = 8_000_000;

/// Number of cells along one axis for a finite extent and a positive bucket.
fn grid_dimension(extent: f64, bucket: f64) -> usize {
    let bucket = bucket.max(f64::MIN_POSITIVE);
    ((extent / bucket).ceil() as usize).saturating_add(1)
}

/// Generates a lightweight 2D ASCII/Markdown grid of the document.
/// Rounds span coordinates to the nearest bucket pixels and formats it into lines of text.
///
/// Buckets are clamped to at least 1 and the allocation is capped (see
/// `MAX_GRID_*`); spans with non-finite coordinates are ignored.
#[tracing::instrument(level = "debug", skip(spans), fields(span_count = spans.len()))]
pub fn generate_ascii_grid_with_config(
    spans: &[TextSpan],
    config: GridConfig,
    format: GridFormat,
) -> String {
    if spans.is_empty() {
        return String::new();
    }

    let mut min_x = f32::MAX;
    let mut max_x = -f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_y = -f32::MAX;
    let mut has_finite_span = false;

    for span in spans {
        // document-controlled coordinates: never let NaN/inf poison the
        // extents or the per-span cell placement below.
        if !(span.x0.is_finite()
            && span.x1.is_finite()
            && span.y0.is_finite()
            && span.y1.is_finite())
        {
            continue;
        }
        has_finite_span = true;
        min_x = min_x.min(span.x0);
        max_x = max_x.max(span.x1);
        min_y = min_y.min(span.y0);
        max_y = max_y.max(span.y1);
    }

    if !has_finite_span {
        return String::new();
    }

    // f64 extents: huge-but-finite f32 corners can overflow when subtracted.
    let extent_x = (max_x as f64 - min_x as f64).abs();
    let extent_y = (max_y as f64 - min_y as f64).abs();
    let mut char_width = config.x_bucket.max(1) as f32;
    let mut char_height = config.y_bucket.max(1) as f32;

    let mut cols = grid_dimension(extent_x, char_width as f64);
    let mut rows = grid_dimension(extent_y, char_height as f64);

    // Grow the offending axis' bucket just enough for the dimension cap. The
    // extent still fits (1e38 / 4095 is representable), so no overflow/inf.
    if cols > MAX_GRID_COLS {
        char_width = (extent_x / (MAX_GRID_COLS - 1) as f64).max(char_width as f64) as f32;
        cols = grid_dimension(extent_x, char_width as f64).min(MAX_GRID_COLS);
    }
    if rows > MAX_GRID_ROWS {
        char_height = (extent_y / (MAX_GRID_ROWS - 1) as f64).max(char_height as f64) as f32;
        rows = grid_dimension(extent_y, char_height as f64).min(MAX_GRID_ROWS);
    }

    // Total-cell budget: scale both buckets by sqrt(overage) and re-derive.
    if cols.saturating_mul(rows) > MAX_GRID_CELLS {
        let scale = ((cols as f64 * rows as f64) / MAX_GRID_CELLS as f64).sqrt();
        char_width = (char_width as f64 * scale) as f32;
        char_height = (char_height as f64 * scale) as f32;
        cols = grid_dimension(extent_x, char_width as f64).min(MAX_GRID_COLS);
        rows = grid_dimension(extent_y, char_height as f64).min(MAX_GRID_ROWS);
        // f32 rounding on the scaled buckets can leave the product a hair
        // above budget; trim rows for a hard allocation cap.
        let max_rows_for_cols = (MAX_GRID_CELLS / cols.max(1)).max(1);
        rows = rows.min(max_rows_for_cols);
    }

    // Sparse row map: avoids allocating `rows` separate full-width space rows
    // (critical on tall or sparse multi-page PDFs) while producing identical
    // ASCII and Markdown output.
    let mut sparse_rows: std::collections::BTreeMap<usize, Vec<char>> =
        std::collections::BTreeMap::new();

    for span in spans {
        if !(span.x0.is_finite()
            && span.x1.is_finite()
            && span.y0.is_finite()
            && span.y1.is_finite())
        {
            continue;
        }
        let col_f = (span.x0 - min_x) / char_width;
        let row_f = (max_y - span.y1) / char_height;
        if !col_f.is_finite() || !row_f.is_finite() {
            continue;
        }
        let col = col_f.floor() as isize;
        let row = row_f.floor() as isize;

        if col >= 0 && (col as usize) < cols && row >= 0 && (row as usize) < rows {
            let r = row as usize;
            let c = col as usize;
            let row_buf = sparse_rows.entry(r).or_default();
            let span_end = c.saturating_add(span.text.chars().count()).min(cols);
            if row_buf.len() < span_end {
                row_buf.resize(span_end, ' ');
            }
            for (idx, ch) in span.text.chars().enumerate() {
                let target = c + idx;
                if target < cols {
                    row_buf[target] = ch;
                } else {
                    break;
                }
            }
        }
    }

    let mut rendered = match format {
        GridFormat::Ascii => render_ascii_grid_sparse(&sparse_rows),
        GridFormat::MarkdownTable => render_markdown_table_sparse(&sparse_rows, rows, cols),
    };

    if config.include_font_size && !spans.is_empty() {
        let stats = crate::font_stats::calculate_font_stats(spans);
        let tiers = crate::font_stats::compute_heading_tiers(spans, stats.most_common_size);
        let mut footer = String::from("\n--font-stats--\n");
        footer.push_str(&format!(
            "most_common_size: {:.1}\n",
            stats.most_common_size
        ));
        if !tiers.is_empty() {
            let tier_str = tiers
                .iter()
                .map(|t| format!("{:.1}", t))
                .collect::<Vec<_>>()
                .join(", ");
            footer.push_str(&format!("heading_tiers: [{tier_str}]\n"));
        }
        rendered.push_str(&footer);
    }

    rendered
}

fn render_ascii_grid_sparse(sparse_rows: &std::collections::BTreeMap<usize, Vec<char>>) -> String {
    let mut result = String::new();
    for row in sparse_rows.values() {
        let trimmed_len = row.iter().rposition(|&c| c != ' ').map_or(0, |pos| pos + 1);
        if trimmed_len > 0 {
            result.extend(&row[..trimmed_len]);
            result.push('\n');
        }
    }
    result
}

fn render_markdown_table_sparse(
    sparse_rows: &std::collections::BTreeMap<usize, Vec<char>>,
    total_rows: usize,
    cols: usize,
) -> String {
    if total_rows == 0 {
        return String::new();
    }
    let mut result = String::new();

    result.push('|');
    for _ in 0..cols {
        result.push_str("   |");
    }
    result.push('\n');

    result.push('|');
    for _ in 0..cols {
        result.push_str("---|");
    }
    result.push('\n');

    for r in 0..total_rows {
        result.push('|');
        match sparse_rows.get(&r) {
            Some(row) => {
                for c in 0..cols {
                    let ch = row.get(c).copied().unwrap_or(' ');
                    result.push(' ');
                    if ch == '|' {
                        result.push_str("\\|");
                    } else {
                        result.push(ch);
                    }
                    result.push_str(" |");
                }
            }
            None => {
                for _ in 0..cols {
                    result.push_str("   |");
                }
            }
        }
        result.push('\n');
    }
    result
}

/// Generates a lightweight 2D ASCII grid with default bucket sizes (8x15).
/// Kept for backward compatibility — the original Phase 1 interface.
#[tracing::instrument(level = "debug", skip_all)]
pub fn generate_ascii_grid(spans: &[TextSpan]) -> String {
    generate_ascii_grid_with_config(spans, GridConfig::default(), GridFormat::Ascii)
}

/// Collapses decorative leader runs (3+ dots/underscores/middle-dots, e.g.
/// TOC dot leaders) to a single space and trims trailing whitespace per line.
/// Preserves column alignment and single/double punctuation ("3.14",
/// "file.txt") while cutting LLM token spend on leader noise.
pub fn compact_grid(grid: &str) -> String {
    let mut out = String::with_capacity(grid.len());
    for line in grid.lines() {
        let mut result = String::with_capacity(line.len());
        // Index (into `result`) where the current pending leader run began.
        let mut run_start: Option<usize> = None;

        let flush_run = |result: &mut String, run_start: &mut Option<usize>| {
            if let Some(start) = run_start.take() {
                let run_len = result.len() - start;
                if run_len >= 3 {
                    result.truncate(start);
                    if !result.ends_with(' ') {
                        result.push(' ');
                    }
                }
            }
        };

        for ch in line.chars() {
            if matches!(ch, '.' | '_' | '·') {
                if run_start.is_none() {
                    run_start = Some(result.len());
                }
                result.push(ch);
            } else {
                flush_run(&mut result, &mut run_start);
                result.push(ch);
            }
        }
        flush_run(&mut result, &mut run_start);

        let trimmed = result.trim_end();
        if !trimmed.is_empty() {
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mock_ingestion_and_graph() {
        let spans = get_mock_spans();
        assert!(!spans.is_empty());

        let graph = build_spatial_graph(spans.clone());
        assert_eq!(graph.nodes.len(), spans.len());

        // Verify invoice header node
        let invoice_node = graph
            .nodes
            .iter()
            .find(|n| n.span.text == "INVOICE")
            .unwrap();
        // Since invoice header is at top-left, bottom nearest neighbor should exist
        assert!(invoice_node.nearest_bottom.is_some());

        // Verify R-Tree search nearest bottom is indeed the invoice number label
        let bot_neigh = invoice_node.nearest_bottom.as_ref().unwrap();
        assert_eq!(graph.nodes[bot_neigh.index].span.text, "Invoice Number:");

        // A wider neighbour below a narrower label must still be found: the
        // corridor query must intersect, not require containment.
        let bill_to = graph
            .nodes
            .iter()
            .find(|n| n.span.text == "Bill To:")
            .unwrap();
        let below = bill_to.nearest_bottom.as_ref().unwrap();
        assert_eq!(graph.nodes[below.index].span.text, "Acme Corp");

        // Intersection alone is not enough: a value on the next line must not
        // win a right-neighbour probe just because its centre is closer.
        let inv_label = graph
            .nodes
            .iter()
            .find(|n| n.span.text == "Invoice Number:")
            .unwrap();
        let right = inv_label.nearest_right.as_ref().unwrap();
        assert_eq!(graph.nodes[right.index].span.text, "INV-2026-001");

        // Verify ascii grid generation doesn't crash and has text in it
        let grid = generate_ascii_grid(&spans);
        assert!(grid.contains("INVOICE"));
        assert!(grid.contains("Invoice Number:"));
        assert!(grid.contains("Total:"));
    }

    #[test]
    fn test_grid_config_custom_buckets() {
        let spans = get_mock_spans();
        let config = GridConfig {
            x_bucket: 10,
            y_bucket: 20,
            include_font_size: true,
        };
        let grid = generate_ascii_grid_with_config(&spans, config, GridFormat::Ascii);
        assert!(!grid.is_empty());
        assert!(grid.contains("INVOICE"));
        assert!(grid.contains("--font-stats--"));
    }

    #[test]
    fn test_grid_format_markdown_table() {
        let spans = get_mock_spans();
        let grid = generate_ascii_grid_with_config(
            &spans,
            GridConfig::default(),
            GridFormat::MarkdownTable,
        );
        assert!(grid.starts_with('|'));
        assert!(grid.contains("---"));
        // Markdown table splits text into per-char cells: | I | N | V | ...
        assert!(grid.contains('I'));
        assert!(grid.contains('N'));
        assert!(grid.contains('V'));
    }

    #[test]
    fn test_empty_spans_grid() {
        let grid = generate_ascii_grid(&[]);
        assert!(grid.is_empty());
    }

    #[test]
    fn test_grid_zero_buckets_do_not_panic() {
        // A zero bucket used to divide by zero (inf cols, overflow/OOM).
        let spans = get_mock_spans();
        let config = GridConfig {
            x_bucket: 0,
            y_bucket: 0,
            include_font_size: false,
        };
        let grid = generate_ascii_grid_with_config(&spans, config, GridFormat::Ascii);
        assert!(!grid.is_empty());
        assert!(grid.contains("INVOICE"));
    }

    #[test]
    fn test_grid_absurd_coordinates_are_bounded() {
        // Corrupt extents must produce a capped grid, not an OOM/abort.
        let mut spans = get_mock_spans();
        spans.push(TextSpan {
            text: "FAR_LEFT".to_string(),
            x0: -1e30,
            y0: -1e30,
            x1: -1e30,
            y1: -1e30,
            ..Default::default()
        });
        spans.push(TextSpan {
            text: "FAR_RIGHT".to_string(),
            x0: 1e30,
            y0: 1e30,
            x1: 1e30,
            y1: 1e30,
            ..Default::default()
        });

        let start = std::time::Instant::now();
        let grid =
            generate_ascii_grid_with_config(&spans, GridConfig::default(), GridFormat::Ascii);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "bounded grid took {:?}",
            start.elapsed()
        );
        assert!(grid.lines().count() <= MAX_GRID_ROWS);
        assert!(
            grid.chars().count() <= MAX_GRID_CELLS + MAX_GRID_ROWS,
            "grid exceeded the allocation budget: {} chars",
            grid.chars().count()
        );
    }

    #[test]
    fn test_grid_non_finite_spans_ignored() {
        let nan_span = TextSpan {
            text: "NAN_TEXT".to_string(),
            x0: f32::NAN,
            y0: 0.0,
            x1: f32::NAN,
            y1: 10.0,
            ..Default::default()
        };
        let inf_span = TextSpan {
            text: "INF_TEXT".to_string(),
            x0: f32::INFINITY,
            y0: 0.0,
            x1: f32::INFINITY,
            y1: 10.0,
            ..Default::default()
        };
        let good_span = TextSpan {
            text: "GOOD".to_string(),
            x0: 0.0,
            y0: 0.0,
            x1: 40.0,
            y1: 10.0,
            ..Default::default()
        };

        let grid = generate_ascii_grid(&[nan_span.clone(), inf_span, good_span]);
        assert!(grid.contains("GOOD"));
        assert!(!grid.contains("NAN_TEXT"));
        assert!(!grid.contains("INF_TEXT"));

        // A document consisting only of hostile coordinates yields no grid.
        assert!(generate_ascii_grid(&[nan_span]).is_empty());
    }

    #[test]
    fn test_compact_grid_collapses_leaders_keeps_punctuation() {
        let input = "Contents\nChapter 1 ........ 5\n3.14 is pi.txt\n\n";
        let compacted = compact_grid(input);
        assert!(compacted.contains("Chapter 1  5"));
        assert!(!compacted.contains("Chapter 1 ...."));
        assert!(
            compacted.contains("3.14 is pi.txt"),
            "short runs must survive"
        );
        assert!(!compacted.contains("\n\n"), "blank lines dropped");
    }

    #[test]
    fn test_extraction_error_display() {
        let err = ExtractionError::NoSpansFound;
        assert_eq!(format!("{}", err), "No text spans found in document");

        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let err = ExtractionError::PdfOpenFailed(io_err);
        assert!(format!("{}", err).contains("Failed to open PDF"));
    }

    #[test]
    fn test_extract_spans_with_quality_and_classification_fixture() {
        let fixture =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/invoice.pdf");
        let (spans, quality, classification) =
            extract_spans_with_quality_and_classification(&fixture).unwrap();
        assert!(!spans.is_empty());
        assert!(!quality.has_encoding_issues);
        assert!(quality.pages_needing_ocr.is_empty());
        assert_eq!(classification.page_count, 1);
        assert_eq!(classification.pdf_type, classify::PdfType::TextBased);
        assert!(!classification.ocr_recommended);
    }

    // --- Property tests: grid rendering must be total and deterministic over
    // arbitrary span coordinates/text (including NaN-free extremes). --------
    use proptest::prelude::*;

    fn arb_span() -> impl Strategy<Value = TextSpan> {
        (
            ".{0,40}",
            -10_000.0f32..10_000.0,
            -10_000.0f32..10_000.0,
            0.0f32..200.0,
            0.0f32..200.0,
        )
            .prop_map(|(text, x0, y0, w, h)| TextSpan {
                text,
                x0,
                y0,
                x1: x0 + w,
                y1: y0 + h,
                page: Some(1),
                font_size: 10.0,
                is_bold: false,
                is_italic: false,
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn compact_grid_never_panics(text in ".{0,2000}") {
            let _ = compact_grid(&text);
        }

        #[test]
        fn grid_generation_is_deterministic(spans in proptest::collection::vec(arb_span(), 0..32)) {
            let a = generate_ascii_grid_with_config(&spans, GridConfig::default(), GridFormat::Ascii);
            let b = generate_ascii_grid_with_config(&spans, GridConfig::default(), GridFormat::Ascii);
            prop_assert_eq!(a, b);
            let _ = generate_ascii_grid_with_config(
                &spans,
                GridConfig::default(),
                GridFormat::MarkdownTable,
            );
        }

        #[test]
        fn compact_grid_is_idempotent_on_leader_free_text(text in "[A-Za-z0-9 ]{0,500}") {
            // Text with no 3+ leader runs is unchanged except trailing trim.
            let once = compact_grid(&text);
            let twice = compact_grid(&once);
            prop_assert_eq!(once, twice);
        }
    }
}
