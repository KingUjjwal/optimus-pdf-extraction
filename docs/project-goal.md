# Optimus project goal

Optimus helps companies process large daily volumes of PDFs from many providers. It automates the work of writing and maintaining one parser per recurring layout. Teams define the data they need, then run approved parsers locally at batch speed.

## Product workflow

1. **Onboard a layout.** Read text and geometry from a representative PDF. Use those inputs and the operator’s extraction instructions to propose a schema for the requested region or fields. The operator can inspect and edit the proposal. The data model must eventually represent typed scalars, objects, and arrays nested as deeply as the document requires.
2. **Build an extractor.** Give an LLM the approved schema, layout, and sample text. Generate Rust, compile it to WebAssembly, and run it against the sample. Feed compilation, execution, and validation errors back to the model within a bounded retry and cost budget.
3. **Prove it generalizes.** Check exact values, types, row order, table associations, and missing fields against independently labeled PDFs. Include a second document with the same layout and different values. Schema conformance and a successful build are necessary gates. Exact holdout results establish extraction quality.
4. **Run at volume.** Fingerprint incoming documents, select the approved extractor, and supply each document’s own data. Warm extraction runs locally without model requests or Rust builds. Export structured records with per-file outcomes so downstream systems can import successes and users can investigate failures.

## Correctness and operational requirements

- The approved schema and scope define the output. An extractor must never silently switch to a different schema, reuse sample values, or guess values that it cannot recover. Unknown, empty, and invalid values must remain distinguishable.
- Layout recognition must tolerate variable content and row counts. An ambiguous match or material layout drift must be surfaced for review. One input file’s failure must leave other results usable.
- Keep the last working extractor available while evaluating a replacement. Publish only validated artifacts. A reader must verify it has the matching metadata and executable. Production routing needs an explicit revision or schema identity if several approved contracts coexist for one layout.
- Keep the supported input scope visible. Start with text-layer PDFs. Scanned, mixed, encrypted, corrupt, or badly decoded inputs require an explicit result when extraction cannot be trusted. OCR is a separate capability that needs its own value-accuracy checks.
- Treat PDFs and generated code as untrusted inputs. Model-backed onboarding sends sample text to the configured provider. Keep regular batch processing local, bound executable resources, and make artifact provenance and per-file failures inspectable.

## Release evidence

- A representative corpus covers scalar fields, multiple tables, multi-page continuation, optional values, nested records, and layout drift. Every approved layout has labeled holdout documents with different values from the onboarding sample.
- The desktop and headless paths demonstrate schema approval, repair diagnostics, cache reuse after restart, changed-value extraction, and structured export. Run same-layout files in parallel and verify cache recovery after interrupted publication.
- Report exact-value and typed-record accuracy alongside per-stage p50, p95, and p99 latency, batch throughput, memory, and model costs. Compare the same corpus, build profile, hardware, and concurrency. Record PDF ingest, warm extraction over prepared input, and cold onboarding separately.

The [performance plan](first-principles-performance-plan.md) tracks the implementation work. Treat performance targets as provisional until measured. A declarative executor (`ExtractionPlan`) can accelerate eligible schemas after it shows exact output parity on holdouts. Generated Rust and WebAssembly remain supported for layouts that need procedural rules, nested structures, or custom parsing.

## Non-negotiables and anti-shortcut rules

To prevent drift or shortcuts while optimizing:

1. **Do not drop general Rust -> WASM expressiveness.** Never replace the LLM-driven Rust -> WASM path with hardcoded per-fixture templates, hardcoded field heuristics, or a closed rule DSL. Any Tier-1 declarative fast path must be opt-in/automatic only when an approved schema lowers cleanly AND proves parity on holdouts; Tier-2 Rust -> WASM stays first-class.
2. **Prove generalization, never sample memorization.** Every onboarded extractor must pass counterfactual perturbation checks (mutating detected field/table values into synthetic sentinels and verifying extracted values track the input) and holdout evaluation on a second PDF with the same layout and different values.
3. **Support real document richness.** Represent typed scalars, nested objects, and repeated/nested arrays cleanly, distinguish `null`/missing from empty or invalid, and handle multi-table and multi-page continuation documents.
4. **Never compromise cache safety for speed.** Atomic staging/publication, `manifest.json` <-> `.wasm` hash verification, schema/revision identity (`schema_blake3`) when multiple contracts share a layout, and preserving the last working artifact during replacement builds are mandatory.
5. **Measure honestly.** Every performance claim in docs or reports must cite the exact benchmark command, fixture/corpus, build profile, concurrency, and measured `p50`/`p95`/`p99`/RSS/accuracy numbers observed after the final edit.
