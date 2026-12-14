use criterion::{black_box, criterion_group, criterion_main, Criterion};
use optimus_core::{
    analyze_text_quality, build_spatial_graph, calculate_font_stats, compute_heading_tiers,
    detect_pdf_type, extract_spans, generate_ascii_grid_with_config, GridConfig, GridFormat,
    TextSpan,
};
use std::path::Path;

fn synthetic_columnar_spans(pages: u32, rows_per_page: usize) -> Vec<TextSpan> {
    let mut spans = Vec::with_capacity(pages as usize * (rows_per_page * 4 + 4));
    for p in 1..=pages {
        let base_y = -((p as f32 - 1.0) * 842.0);
        for (i, hdr) in ["Date", "Description", "Qty", "Amount"].iter().enumerate() {
            let x0 = 50.0 + i as f32 * 120.0;
            spans.push(TextSpan {
                text: (*hdr).to_string(),
                x0,
                y0: base_y + 740.0,
                x1: x0 + 70.0,
                y1: base_y + 754.0,
                page: Some(p),
                font_size: 11.0,
                is_bold: true,
                is_italic: false,
            });
        }
        for r in 0..rows_per_page {
            let y0 = base_y + 715.0 - r as f32 * 16.0;
            let row_vals = [
                "01-Jun-2026".to_owned(),
                format!("Service item #{r}"),
                format!("{}", (r % 9) + 1),
                format!("${:.2}", (r as f32 + 1.0) * 12.50),
            ];
            for (c, txt) in row_vals.into_iter().enumerate() {
                let x0 = 50.0 + c as f32 * 120.0;
                spans.push(TextSpan {
                    text: txt,
                    x0,
                    y0,
                    x1: x0 + 90.0,
                    y1: y0 + 12.0,
                    page: Some(p),
                    font_size: 10.0,
                    is_bold: false,
                    is_italic: false,
                });
            }
        }
    }
    spans
}

fn bench_fixture_ingest(c: &mut Criterion) {
    let mut group = c.benchmark_group("core_pipeline_e2e");
    group.sample_size(20);

    let invoice = Path::new("tests/fixtures/invoice.pdf");
    if invoice.exists() {
        group.bench_function("invoice_extract_classify_quality", |b| {
            b.iter(|| {
                let spans = extract_spans(black_box(invoice)).unwrap();
                let ty = detect_pdf_type(black_box(invoice)).unwrap();
                let q = analyze_text_quality(&spans);
                black_box((spans.len(), ty.pdf_type, q.has_encoding_issues))
            })
        });

        let spans = extract_spans(invoice).unwrap();
        group.bench_function("invoice_graph_and_grid", |b| {
            b.iter(|| {
                let graph = build_spatial_graph(black_box(&spans));
                let grid = generate_ascii_grid_with_config(
                    black_box(&spans),
                    GridConfig {
                        x_bucket: 8,
                        y_bucket: 15,
                        include_font_size: true,
                    },
                    GridFormat::Ascii,
                );
                black_box((graph.nodes.len(), grid.len()))
            })
        });
    }

    let large_spans = synthetic_columnar_spans(100, 40);
    group.bench_function("100p_text_quality_and_font_stats", |b| {
        b.iter(|| {
            let q = analyze_text_quality(black_box(&large_spans));
            let fs = calculate_font_stats(black_box(&large_spans));
            let tiers = compute_heading_tiers(black_box(&large_spans), fs.most_common_size);
            black_box((q.has_encoding_issues, tiers.len()))
        })
    });

    group.bench_function("100p_grid_with_font_stats", |b| {
        b.iter(|| {
            generate_ascii_grid_with_config(
                black_box(&large_spans),
                GridConfig {
                    x_bucket: 8,
                    y_bucket: 15,
                    include_font_size: true,
                },
                GridFormat::Ascii,
            )
        })
    });

    // Keep 20-page spatial graph inside fast sample time while exposing O(N^2) vs O(N log N).
    let medium_spans = synthetic_columnar_spans(20, 40);
    group.bench_function("20p_build_spatial_graph", |b| {
        b.iter(|| build_spatial_graph(black_box(&medium_spans)))
    });

    group.finish();
}

criterion_group!(benches, bench_fixture_ingest);
criterion_main!(benches);
