use anyhow::Result;
use optimus_eval::evaluate_corpus;
use std::path::PathBuf;

fn main() -> Result<()> {
    let mut fixtures = None;
    let mut extract = false;
    for arg in std::env::args_os().skip(1) {
        if arg == "--extract" {
            extract = true;
        } else {
            anyhow::ensure!(
                fixtures.is_none(),
                "usage: optimus-eval [--extract] [fixtures-dir]"
            );
            fixtures = Some(PathBuf::from(arg));
        }
    }
    let fixtures = fixtures.unwrap_or_else(|| PathBuf::from("optimus-core/tests/fixtures"));

    let results = evaluate_corpus(&fixtures)?;
    if results.is_empty() {
        anyhow::bail!(
            "No scored fixtures found in {:?} (need `<name>.pdf` + `<name>.ground_truth.json`)",
            fixtures
        );
    }

    println!(
        "{:<20} {:>6} {:>8} {:>8} {:>8} {:>8} {:>8}",
        "case", "spans", "f-prec", "f-recall", "f-F1", "kv-prec", "kv-recall"
    );
    println!("{}", "-".repeat(66));
    let mut f1_sum = 0.0;
    for r in &results {
        println!(
            "{:<20} {:>6} {:>8.3} {:>8.3} {:>8.3} {:>8.3} {:>8.3}",
            r.name,
            r.spans,
            r.field_precision,
            r.field_recall,
            r.field_f1,
            r.kv_precision,
            r.kv_recall
        );
        f1_sum += r.field_f1;
    }
    println!("{}", "-".repeat(66));
    if !results.is_empty() {
        println!(
            "{:<20} {:>6} {:>8} {:>8} {:>8.3}",
            "mean",
            "",
            "",
            "",
            f1_sum / results.len() as f64
        );
    }
    if extract {
        optimus_eval::evaluate_extraction(&fixtures)?;
    }
    Ok(())
}
