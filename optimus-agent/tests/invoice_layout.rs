//! Real-fixture geometry checks for the deterministic layout helpers.

use optimus_core::{build_spatial_graph, extract_spans};

#[test]
fn bill_to_label_has_acme_corp_as_bottom_neighbour() {
    let spans = extract_spans("../optimus-core/tests/fixtures/invoice.pdf")
        .expect("extract invoice.pdf spans");
    let graph = build_spatial_graph(&spans);
    let flat = optimus_agent::serialize_flat_graph(&graph);

    let line = flat
        .lines()
        .find(|l| l.starts_with("Bill To:|"))
        .unwrap_or_else(|| panic!("no Bill To: line in flat graph:\n{flat}"));
    let fields: Vec<&str> = line.split('|').collect();
    // text|top|bottom|left|right|x0|y0|x1|y1
    assert_eq!(
        fields.get(2).copied(),
        Some("Acme Corp"),
        "Bill To: bottom neighbour should be Acme Corp, line={line:?}"
    );
}
