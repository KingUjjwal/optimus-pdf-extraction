//! Text-quality detection: deciding when an extracted text layer is too broken
//! to serve and a page should be flagged for OCR.
//!
//! Extraction can produce plausible-looking bytes that are actually garbage —
//! failed CID->Unicode mappings, broken ToUnicode CMaps, mojibake. These
//! detectors catch that so callers can route pages to OCR or warn the user.
//! Ported from firecrawl/pdf-inspector `src/text_quality.rs` (MIT).
//!
//! Detection classes, roughly by signal:
//! - **Replacement runs**: U+FFFD clusters.
//! - **Private-use / C1-control runs**: CID passthrough landing in PUA or the C1 block.
//! - **Dollar-as-space**: `Word$Word$Word` from broken CMaps.
//! - **Non-alphanumeric dominance**: symbol soup.
//! - **Substitution-cipher letter statistics**: pure-ASCII output whose letter
//!   distribution is a permutation of natural language.

use crate::TextSpan;
use std::collections::BTreeMap;

/// OCR reason codes, kept string-stable for frontend/event consumption.
pub const OCR_REASON_SCANNED: &str = "scanned";
pub const OCR_REASON_NO_TEXT: &str = "no_text";
pub const OCR_REASON_VECTOR_TEXT: &str = "vector_text";
pub const OCR_REASON_SUSPECTED_GARBLED_TEXT: &str = "suspected_garbled_text";

/// English letter frequencies (percent, a-z). Every Latin-script language in
/// the eval corpus scores >= 0.80 cosine similarity against it, while
/// substitution-cipher text scores ~0.53.
const ENGLISH_LETTER_FREQ: [f64; 26] = [
    8.2, 1.5, 2.8, 4.3, 12.7, 2.2, 2.0, 6.1, 7.0, 0.15, 0.8, 4.0, 2.4, 6.7, 7.5, 1.9, 0.1, 6.0,
    6.3, 9.1, 2.8, 1.0, 2.4, 0.15, 2.0, 0.07,
];

/// Letter statistics for detecting substitution-cipher garbling: broken
/// ToUnicode CMaps shift every character by a per-range constant (e.g.
/// `Certificate` extracted as `8VceZWZTReV`). Such text is 100% printable
/// ASCII with word-like token lengths, so it defeats `is_garbage_text` and
/// produces no replacement characters.
#[derive(Debug, Default)]
struct CipherGarbleStats {
    letter_counts: [u32; 26],
    ascii_letters: usize,
    ascii_vowels: usize,
    latin_ext_letters: usize,
    non_latin_letters: usize,
    letter_bigrams: usize,
    case_shift_bigrams: usize,
}

impl CipherGarbleStats {
    #[inline]
    fn add_ascii_byte(&mut self, b: u8, prev_ascii: &mut Option<u8>) {
        if b.is_ascii_alphabetic() {
            let lower = b.to_ascii_lowercase();
            let idx = (lower - b'a') as usize;
            self.letter_counts[idx] += 1;
            self.ascii_letters += 1;
            if matches!(lower, b'a' | b'e' | b'i' | b'o' | b'u') {
                self.ascii_vowels += 1;
            }
            if let Some(p) = *prev_ascii {
                self.letter_bigrams += 1;
                if p.is_ascii_lowercase() && b.is_ascii_uppercase() {
                    self.case_shift_bigrams += 1;
                }
            }
            *prev_ascii = Some(b);
        } else {
            *prev_ascii = None;
        }
    }

    /// Cosine similarity between the observed letter histogram and English
    /// letter frequencies. A shifted alphabet permutes the histogram, which
    /// destroys the similarity regardless of the shift amount.
    fn english_cosine(&self) -> f64 {
        if self.ascii_letters == 0 {
            return 1.0;
        }
        let n = self.ascii_letters as f64;
        let mut dot = 0.0;
        let mut norm_obs = 0.0;
        for (count, freq) in self.letter_counts.iter().zip(ENGLISH_LETTER_FREQ) {
            let p = *count as f64 / n;
            dot += p * freq;
            norm_obs += p * p;
        }
        let norm_en = ENGLISH_LETTER_FREQ
            .iter()
            .map(|f| f * f)
            .sum::<f64>()
            .sqrt();
        dot / (norm_obs.sqrt() * norm_en)
    }

    /// Cosine similarity comparing the *shape* of the frequency profile
    /// (both sorted descending), ignoring which letter sits where. A
    /// substitution cipher is a bijection, so it preserves this shape exactly.
    fn english_shape_cosine(&self) -> f64 {
        if self.ascii_letters == 0 {
            return 1.0;
        }
        let n = self.ascii_letters as f64;
        let mut obs: [f64; 26] = std::array::from_fn(|i| self.letter_counts[i] as f64 / n);
        obs.sort_unstable_by(|a, b| b.total_cmp(a));
        let mut en = ENGLISH_LETTER_FREQ;
        en.sort_unstable_by(|a, b| b.total_cmp(a));

        let dot: f64 = obs.iter().zip(en).map(|(o, e)| o * e).sum();
        let norm_obs = obs.iter().map(|o| o * o).sum::<f64>().sqrt();
        let norm_en = en.iter().map(|e| e * e).sum::<f64>().sqrt();
        dot / (norm_obs * norm_en)
    }

    fn looks_garbled(&self) -> bool {
        if self.ascii_letters < 200
            || self.non_latin_letters > self.ascii_letters + self.latin_ext_letters
        {
            return false;
        }
        let vowel_ratio = self.ascii_vowels as f64 / self.ascii_letters as f64;
        if vowel_ratio > 0.30 {
            return false;
        }
        let case_shifts = self.letter_bigrams >= 100
            && self.case_shift_bigrams as f64 >= self.letter_bigrams as f64 * 0.10;
        let permuted_language = self.english_cosine() < 0.60 && self.english_shape_cosine() >= 0.90;
        case_shifts || permuted_language
    }
}

/// Single-pass per-span metrics avoiding repeated UTF-8 scans and `Vec<char>` allocations.
struct SpanScan {
    non_ws: usize,
    is_garbage: bool,
    dollar_as_space: bool,
    cid_garbage: bool,
    cid_control_token: bool,
    private_use_run: bool,
    replacement_chars: usize,
    longest_replacement_run: usize,
}

#[inline]
fn flush_garbage_run(ch: char, run_len: usize, alphanum: &mut usize, non_alphanum: &mut usize) {
    if run_len == 0 {
        return;
    }
    let is_decorative_leader = matches!(ch, '.' | '_' | '·') && run_len >= 3;
    if is_decorative_leader || ch.is_whitespace() || matches!(ch, '#' | '*' | '|' | '-' | '\n') {
        return;
    }
    if ch.is_alphanumeric() {
        *alphanum += run_len;
    } else {
        *non_alphanum += run_len;
    }
}

fn scan_span(text: &str, cipher_garble: Option<&mut CipherGarbleStats>) -> SpanScan {
    if text.is_ascii() {
        return scan_ascii_span(text.as_bytes(), cipher_garble);
    }
    scan_unicode_span(text, cipher_garble)
}

fn scan_ascii_span(bytes: &[u8], mut cipher_garble: Option<&mut CipherGarbleStats>) -> SpanScan {
    let mut non_ws = 0usize;
    let mut total_dollars = 0usize;
    let mut letter_dollar_letter = 0usize;
    let mut alphanum = 0usize;
    let mut non_alphanum = 0usize;
    let mut run_ch = 0u8;
    let mut run_len = 0usize;
    let mut prev_cipher: Option<u8> = None;

    for (idx, &b) in bytes.iter().enumerate() {
        if !b.is_ascii_whitespace() {
            non_ws += 1;
        }
        if b == b'$' {
            total_dollars += 1;
            if idx > 0
                && idx + 1 < bytes.len()
                && bytes[idx - 1].is_ascii_alphabetic()
                && bytes[idx + 1].is_ascii_alphabetic()
            {
                letter_dollar_letter += 1;
            }
        }
        if let Some(ref mut cg) = cipher_garble {
            cg.add_ascii_byte(b, &mut prev_cipher);
        }
        if run_len > 0 && b == run_ch {
            run_len += 1;
        } else {
            if run_len > 0 {
                flush_garbage_run(run_ch as char, run_len, &mut alphanum, &mut non_alphanum);
            }
            run_ch = b;
            run_len = 1;
        }
    }
    if run_len > 0 {
        flush_garbage_run(run_ch as char, run_len, &mut alphanum, &mut non_alphanum);
    }

    let garbage_total = alphanum + non_alphanum;
    let is_garbage = garbage_total >= 50 && alphanum * 2 < garbage_total;
    let dollar_as_space = total_dollars > 10
        && (letter_dollar_letter > 20 || letter_dollar_letter * 2 > total_dollars);

    // ASCII never contains U+FFFD, PUA (E000..), C1 (0080..009F), or high-Latin.
    SpanScan {
        non_ws,
        is_garbage,
        dollar_as_space,
        cid_garbage: is_garbage,
        cid_control_token: false,
        private_use_run: false,
        replacement_chars: 0,
        longest_replacement_run: 0,
    }
}

fn scan_unicode_span(text: &str, mut cipher_garble: Option<&mut CipherGarbleStats>) -> SpanScan {
    let mut non_ws = 0usize;
    let mut total_dollars = 0usize;
    let mut letter_dollar_letter = 0usize;
    let mut alphanum = 0usize;
    let mut non_alphanum = 0usize;
    let mut run_ch = '\0';
    let mut run_len = 0usize;

    let mut c1_control = 0usize;
    let mut high_latin = 0usize;
    let mut ascii_letters = 0usize;

    let mut tok_total = 0usize;
    let mut tok_c1 = 0usize;
    let mut cid_control_token = false;

    let mut private_use = 0usize;
    let mut pua_cur_run = 0usize;
    let mut pua_longest_run = 0usize;

    let mut replacement = 0usize;
    let mut repl_cur_run = 0usize;
    let mut repl_longest_run = 0usize;

    let mut prev_cipher: Option<u8> = None;
    let mut prev_ascii_alpha = false;
    let mut prev_was_dollar_after_alpha = false;

    for ch in text.chars() {
        let is_ascii_alpha = ch.is_ascii_alphabetic();
        if prev_was_dollar_after_alpha && is_ascii_alpha {
            letter_dollar_letter += 1;
        }
        prev_was_dollar_after_alpha = ch == '$' && prev_ascii_alpha;
        prev_ascii_alpha = is_ascii_alpha;

        if ch == '$' {
            total_dollars += 1;
        }

        if let Some(ref mut cg) = cipher_garble {
            if is_ascii_alpha {
                cg.add_ascii_byte(ch as u8, &mut prev_cipher);
            } else {
                if ch.is_alphabetic() {
                    if matches!(ch as u32, 0xC0..=0x24F | 0x1E00..=0x1EFF) {
                        cg.latin_ext_letters += 1;
                    } else {
                        cg.non_latin_letters += 1;
                    }
                }
                prev_cipher = None;
            }
        }

        if run_len > 0 && ch == run_ch {
            run_len += 1;
        } else {
            if run_len > 0 {
                flush_garbage_run(run_ch, run_len, &mut alphanum, &mut non_alphanum);
            }
            run_ch = ch;
            run_len = 1;
        }

        if ch == '\u{FFFD}' {
            replacement += 1;
            repl_cur_run += 1;
            repl_longest_run = repl_longest_run.max(repl_cur_run);
        } else {
            repl_cur_run = 0;
        }

        if ch.is_whitespace() {
            pua_cur_run = 0;
            if tok_total >= 5 && tok_c1 >= 2 && tok_c1 * 20 >= tok_total {
                cid_control_token = true;
            }
            tok_total = 0;
            tok_c1 = 0;
            continue;
        }

        non_ws += 1;
        tok_total += 1;
        if is_ascii_alpha {
            ascii_letters += 1;
        }
        if ('\u{0080}'..='\u{009F}').contains(&ch) {
            c1_control += 1;
            tok_c1 += 1;
        } else if ('\u{00A0}'..='\u{00FF}').contains(&ch) && ch != '·' {
            high_latin += 1;
        }

        if is_private_use_char(ch) {
            private_use += 1;
            pua_cur_run += 1;
            pua_longest_run = pua_longest_run.max(pua_cur_run);
        } else {
            pua_cur_run = 0;
        }
    }
    if run_len > 0 {
        flush_garbage_run(run_ch, run_len, &mut alphanum, &mut non_alphanum);
    }
    if tok_total >= 5 && tok_c1 >= 2 && tok_c1 * 20 >= tok_total {
        cid_control_token = true;
    }

    let garbage_total = alphanum + non_alphanum;
    let is_garbage = garbage_total >= 50 && alphanum * 2 < garbage_total;
    let dollar_as_space = total_dollars > 10
        && (letter_dollar_letter > 20 || letter_dollar_letter * 2 > total_dollars);
    let cid_garbage = is_garbage
        || (non_ws >= 5
            && ((c1_control >= 2 && c1_control * 20 >= non_ws)
                || (non_ws >= 20 && high_latin * 5 >= non_ws * 2 && ascii_letters * 3 < non_ws)));
    let private_use_run = private_use > 0
        && (pua_longest_run >= 3 || (non_ws >= 5 && private_use >= 2 && private_use * 2 >= non_ws));

    SpanScan {
        non_ws,
        is_garbage,
        dollar_as_space,
        cid_garbage,
        cid_control_token,
        private_use_run,
        replacement_chars: replacement,
        longest_replacement_run: repl_longest_run,
    }
}

/// Check if extracted text is predominantly garbage (non-alphanumeric).
/// Real text in any language has >50% alphanumeric characters.
pub fn is_garbage_text(markdown: &str) -> bool {
    scan_span(markdown, None).is_garbage
}

/// Detect broken font encodings: U+FFFD replacement chars, dollar-as-space,
/// or substitution-cipher letter statistics.
pub fn detect_encoding_issues(markdown: &str) -> bool {
    let mut stats = CipherGarbleStats::default();
    let scan = scan_span(markdown, Some(&mut stats));
    scan.replacement_chars > 0 || scan.dollar_as_space || stats.looks_garbled()
}

/// Detect garbage from failed CID-to-Unicode mapping on Identity-H fonts:
/// C1 control chars or CID-as-Latin-1 mojibake. Falls back to
/// `is_garbage_text` for non-alphanumeric-heavy patterns.
pub fn is_cid_garbage(text: &str) -> bool {
    scan_span(text, None).cid_garbage
}

fn is_private_use_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextSpanIssueKind {
    Replacement,
    Strong,
}

impl SpanScan {
    fn issue_kind(&self) -> Option<TextSpanIssueKind> {
        if self.non_ws == 0 {
            return None;
        }
        if self.dollar_as_space
            || self.private_use_run
            || self.cid_garbage
            || self.cid_control_token
        {
            return Some(TextSpanIssueKind::Strong);
        }
        if self.longest_replacement_run >= 2 || self.replacement_chars >= 3 {
            return Some(TextSpanIssueKind::Replacement);
        }
        None
    }
}

/// True when a single span carries a *strong* decoding issue (PUA, C1
/// controls, dollar-as-space, CID garbage) that makes it unsafe to serve.
/// Used for span-level filtering.
pub fn span_has_strong_issue(text: &str) -> bool {
    matches!(
        scan_span(text, None).issue_kind(),
        Some(TextSpanIssueKind::Strong)
    )
}

#[derive(Debug, Default)]
struct PageTextQualityEvidence {
    chars: usize,
    replacement_chars: usize,
    replacement_spans: usize,
    longest_replacement_run: usize,
    strong_issue: bool,
    cipher_garble: CipherGarbleStats,
}

fn page_replacement_evidence_needs_ocr(evidence: &PageTextQualityEvidence) -> bool {
    if evidence.replacement_chars == 0 || evidence.chars == 0 {
        return false;
    }
    if evidence.chars <= 80 && evidence.longest_replacement_run >= 2 {
        return true;
    }
    let replacement_density_bps = evidence.replacement_chars * 10_000 / evidence.chars;
    let enough_bad_text = evidence.replacement_chars >= 12 && replacement_density_bps >= 500;
    let repeated_bad_spans = evidence.replacement_spans >= 3 && replacement_density_bps >= 250;
    let long_bad_run = evidence.longest_replacement_run >= 8 && replacement_density_bps >= 250;

    enough_bad_text || repeated_bad_spans || long_bad_run
}

/// Result of analyzing extracted spans for decoding/encoding quality.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TextQualityReport {
    pub has_encoding_issues: bool,
    /// 1-indexed page numbers whose text layer is too broken to trust.
    pub pages_needing_ocr: Vec<u32>,
    /// 1-indexed page -> reason codes (see `OCR_REASON_*`).
    pub reasons_by_page: BTreeMap<u32, Vec<String>>,
}

impl TextQualityReport {
    /// True when the whole text layer looks healthy enough to run through
    /// schema inference and LLM codegen.
    pub fn is_usable(&self) -> bool {
        !self.has_encoding_issues
    }
}

/// Accumulates per-page evidence and flags pages whose text layer is garbled.
/// Localized bad spans on an otherwise clean page are caught without a single
/// span having to condemn the page.
pub fn analyze_text_quality(spans: &[TextSpan]) -> TextQualityReport {
    let mut pages: Vec<(u32, PageTextQualityEvidence)> = Vec::new();

    for span in spans {
        let page = span.page.unwrap_or(0);
        // Spans arrive grouped by page; check the tail first to avoid searching/allocating.
        let evidence = if pages.last().is_some_and(|(p, _)| *p == page) {
            &mut pages.last_mut().unwrap().1
        } else if let Some(pos) = pages.iter().position(|(p, _)| *p == page) {
            &mut pages[pos].1
        } else {
            pages.push((page, PageTextQualityEvidence::default()));
            &mut pages.last_mut().unwrap().1
        };

        let scan = scan_span(&span.text, Some(&mut evidence.cipher_garble));
        evidence.chars += scan.non_ws;
        match scan.issue_kind() {
            Some(TextSpanIssueKind::Strong) => {
                evidence.strong_issue = true;
            }
            Some(TextSpanIssueKind::Replacement) => {
                evidence.replacement_chars += scan.replacement_chars;
                evidence.replacement_spans += 1;
                evidence.longest_replacement_run = evidence
                    .longest_replacement_run
                    .max(scan.longest_replacement_run);
            }
            None => {}
        }
    }

    let mut reasons_by_page = BTreeMap::<u32, Vec<String>>::new();
    for (page, evidence) in pages {
        if evidence.strong_issue
            || page_replacement_evidence_needs_ocr(&evidence)
            || evidence.cipher_garble.looks_garbled()
        {
            reasons_by_page.insert(page, vec![OCR_REASON_SUSPECTED_GARBLED_TEXT.to_string()]);
        }
    }

    let pages_needing_ocr: Vec<u32> = reasons_by_page.keys().copied().collect();
    TextQualityReport {
        has_encoding_issues: !pages_needing_ocr.is_empty(),
        pages_needing_ocr,
        reasons_by_page,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, page: u32) -> TextSpan {
        TextSpan {
            text: text.into(),
            x0: 0.0,
            y0: 0.0,
            x1: 10.0,
            y1: 10.0,
            page: Some(page),
            font_size: 0.0,
            is_bold: false,
            is_italic: false,
        }
    }

    #[test]
    fn garbage_symbol_soup_detected() {
        let soup = "----1-.-.-.___  --.-. .._ I_---.".repeat(6);
        assert!(is_garbage_text(&soup));
    }

    #[test]
    fn real_text_passes() {
        assert!(!is_garbage_text(
            "Invoice Number: INV-2026-001 dated 23 May 2026"
        ));
        assert!(!is_garbage_text("Acme Corp, 123 Main Street"));
    }

    #[test]
    fn replacement_chars_detected() {
        assert!(detect_encoding_issues("Total: \u{FFFD}\u{FFFD}\u{FFFD}.50"));
    }

    #[test]
    fn dollar_as_space_detected() {
        let bad = "word$".repeat(20) + "word";
        assert!(detect_encoding_issues(&bad));
    }

    #[test]
    fn substitution_cipher_detected() {
        // Shifted-alphabet garble like broken ToUnicode output, repeated to
        // satisfy the >=200-letter statistical sample guard.
        let garble = "8VceZWZTReVkZWPRjReV aWV ".repeat(20);
        assert!(detect_encoding_issues(&garble));
    }

    #[test]
    fn cid_c1_control_detected() {
        assert!(is_cid_garbage(
            "A\u{0082}\u{0093}B\u{0082}\u{0093}C\u{0082}\u{0093}D\u{0082}\u{0093}"
        ));
    }

    #[test]
    fn private_use_run_detected() {
        assert!(span_has_strong_issue("\u{E000}\u{E001}\u{E002}\u{E003}"));
    }

    #[test]
    fn clean_document_usable() {
        let spans = vec![
            span("Invoice Number: INV-001", 1),
            span("Date: 2026-05-23", 1),
            span("Total: $500.50", 1),
        ];
        let report = analyze_text_quality(&spans);
        assert!(report.is_usable());
        assert!(report.pages_needing_ocr.is_empty());
    }

    #[test]
    fn garbled_page_flagged_but_clean_page_spared() {
        let spans = vec![
            span("INVOICE", 1),
            span("Invoice Number: INV-001", 1),
            span("This is a perfectly clean body text line", 2),
            span("The quick brown fox jumps over the lazy dog", 2),
            span(
                "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}",
                2,
            ),
            span("More clean text on page two", 2),
        ];
        let report = analyze_text_quality(&spans);
        assert!(report.has_encoding_issues);
        assert!(report.reasons_by_page.contains_key(&2));
    }

    #[test]
    fn short_math_does_not_condemn_page() {
        let spans = vec![
            span("x = 2", 1),
            span("The equation above solves for the unknown variable x", 1),
            span("E = mc2 (12)", 1),
        ];
        let report = analyze_text_quality(&spans);
        assert!(report.is_usable());
    }

    // --- Property tests: the quality detectors run over untrusted extracted
    // text, so they must never panic and must be deterministic. -------------
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn detectors_never_panic(text in ".{0,600}") {
            let _ = is_garbage_text(&text);
            let _ = detect_encoding_issues(&text);
            let _ = is_cid_garbage(&text);
            let _ = span_has_strong_issue(&text);
        }

        #[test]
        fn detectors_are_deterministic(text in ".{0,400}") {
            prop_assert_eq!(is_garbage_text(&text), is_garbage_text(&text));
            prop_assert_eq!(detect_encoding_issues(&text), detect_encoding_issues(&text));
            prop_assert_eq!(is_cid_garbage(&text), is_cid_garbage(&text));
        }

        #[test]
        fn analyze_text_quality_never_panics(
            texts in proptest::collection::vec(".{0,120}", 0..24),
            pages in proptest::collection::vec(1u32..8, 0..24),
        ) {
            let n = texts.len().min(pages.len());
            let spans: Vec<TextSpan> = (0..n)
                .map(|i| span(&texts[i], pages[i]))
                .collect();
            let report = analyze_text_quality(&spans);
            // pages_needing_ocr is sorted and deduped.
            let mut sorted = report.pages_needing_ocr.clone();
            sorted.sort_unstable();
            sorted.dedup();
            prop_assert_eq!(sorted, report.pages_needing_ocr);
        }
    }
}
