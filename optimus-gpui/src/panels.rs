//! UI panel rendering for `OptimusApp`.

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{
    alert::Alert,
    button::{Button, ButtonVariants},
    empty::{
        Empty as EmptyState, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant,
        EmptyTitle,
    },
    input::{Input, Textarea},
    label::Label,
    separator::Separator,
    spinner::Spinner,
    tab::{Tab, TabBar},
    tag::Tag,
    ActiveTheme, Disableable, Icon, IconName, Sizable, Size, Theme, ThemeMode,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use optimus_gpui::{
    array_table_columns, format_bytes, grid_cap_status, parse_schema_field_count, record_cell,
    short_id, tokenize_rust_line, value_text, RustTokenKind, LLM_PROMPT_GRID_CAP,
};

use crate::{OptimusApp, StatusKind};

/// Standard elevated card used on workspace (`cx.theme().background`) surfaces.
fn card_div(cx: &App) -> Div {
    div()
        .p_3()
        .bg(cx.theme().secondary)
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius_lg)
}

/// Crisp inner card used inside the `cx.theme().sidebar` left rail.
fn sidebar_card_div(cx: &App) -> Div {
    div()
        .p_3()
        .bg(cx.theme().background)
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius_lg)
}

fn section_title(title: &str, cx: &App) -> Div {
    div()
        .text_xs()
        .font_semibold()
        .text_color(cx.theme().muted_foreground)
        .child(title.to_string())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Theme-aware readable warning text color (bright yellow in Dark mode, foreground in Light mode).
fn warning_text_color(cx: &App) -> Hsla {
    if cx.theme().is_dark() {
        cx.theme().warning
    } else {
        cx.theme().foreground
    }
}

fn kpi_card(label: &str, value: impl Into<String>, accent: Option<Hsla>, cx: &App) -> Div {
    let value_color = accent.unwrap_or(cx.theme().foreground);
    div()
        .flex_1()
        .min_w(px(120.))
        .px_3()
        .py_2()
        .bg(cx.theme().secondary)
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius)
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(label.to_string()),
        )
        .child(
            div()
                .text_sm()
                .font_semibold()
                .font_family(cx.theme().mono_font_family.clone())
                .text_color(value_color)
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(value.into()),
        )
}

fn confidence_tag(level: &str) -> Tag {
    match level {
        "exact" => Tag::success().with_size(Size::XSmall).child("exact"),
        "heuristic" => Tag::warning().with_size(Size::XSmall).child("heuristic"),
        "fuzzy" => Tag::danger().with_size(Size::XSmall).child("fuzzy"),
        other => Tag::secondary()
            .with_size(Size::XSmall)
            .child(other.to_string()),
    }
}

fn schema_source_tag(source: &str) -> Tag {
    if source.starts_with("LLM") {
        Tag::primary()
            .with_size(Size::XSmall)
            .child(source.to_string())
    } else if source == "Cached" {
        Tag::success()
            .with_size(Size::XSmall)
            .child(source.to_string())
    } else if source.starts_with("Heuristic") {
        Tag::warning()
            .with_size(Size::XSmall)
            .child(source.to_string())
    } else {
        Tag::secondary()
            .with_size(Size::XSmall)
            .child(source.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepState {
    Completed,
    Active,
    Error,
    Pending,
}

fn render_pipeline_step(
    id: &'static str,
    step_num: &str,
    title: &str,
    subtitle: String,
    state: StepState,
    cx: &App,
) -> Stateful<Div> {
    let (bg, border, badge_bg, badge_fg, title_fg) = match state {
        StepState::Completed => (
            cx.theme().success.opacity(0.08),
            cx.theme().success.opacity(0.35),
            cx.theme().success,
            cx.theme().success_foreground,
            cx.theme().foreground,
        ),
        StepState::Active => (
            cx.theme().primary.opacity(0.12),
            cx.theme().primary.opacity(0.45),
            cx.theme().primary,
            cx.theme().primary_foreground,
            cx.theme().foreground,
        ),
        StepState::Error => (
            cx.theme().danger.opacity(0.10),
            cx.theme().danger.opacity(0.45),
            cx.theme().danger,
            cx.theme().danger_foreground,
            cx.theme().danger,
        ),
        StepState::Pending => (
            cx.theme().muted.opacity(0.35),
            cx.theme().border,
            cx.theme().muted,
            cx.theme().muted_foreground,
            cx.theme().muted_foreground,
        ),
    };

    let badge_content: AnyElement = match state {
        StepState::Completed => Icon::new(IconName::Check)
            .text_color(badge_fg)
            .into_any_element(),
        StepState::Error => Icon::new(IconName::CircleX)
            .text_color(badge_fg)
            .into_any_element(),
        _ => div()
            .text_xs()
            .font_bold()
            .text_color(badge_fg)
            .child(step_num.to_string())
            .into_any_element(),
    };

    div()
        .id(id)
        .flex_1()
        .min_w(px(160.))
        .px_2p5()
        .py_1p5()
        .rounded(cx.theme().radius)
        .bg(bg)
        .border_1()
        .border_color(border)
        .cursor_pointer()
        .hover(|s| s.bg(cx.theme().accent.opacity(0.7)))
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(22.))
                .h(px(22.))
                .flex_shrink_0()
                .rounded_full()
                .bg(badge_bg)
                .flex()
                .items_center()
                .justify_center()
                .child(badge_content),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(title_fg)
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(subtitle),
                ),
        )
}

fn render_highlighted_rust_line(line: &str, cx: &App) -> AnyElement {
    if line.is_empty() {
        return div()
            .text_xs()
            .font_family(cx.theme().mono_font_family.clone())
            .whitespace_nowrap()
            .child(" ")
            .into_any_element();
    }

    let mut offset = 0usize;
    let mut highlights = Vec::new();
    for tok in tokenize_rust_line(line) {
        let end = offset + tok.text.len();
        if tok.kind != RustTokenKind::Plain {
            let color = match tok.kind {
                RustTokenKind::Keyword => cx.theme().magenta,
                RustTokenKind::Type => cx.theme().cyan,
                RustTokenKind::String => cx.theme().green,
                RustTokenKind::Comment => cx.theme().muted_foreground,
                RustTokenKind::Attribute | RustTokenKind::Number => cx.theme().yellow,
                RustTokenKind::MacroOrFn => cx.theme().blue,
                RustTokenKind::Plain => cx.theme().foreground,
            };
            highlights.push((
                offset..end,
                HighlightStyle {
                    color: Some(color),
                    ..Default::default()
                },
            ));
        }
        offset = end;
    }

    div()
        .text_xs()
        .font_family(cx.theme().mono_font_family.clone())
        .text_color(cx.theme().foreground)
        .whitespace_nowrap()
        .child(StyledText::new(line.to_string()).with_highlights(highlights))
        .into_any_element()
}

fn render_array_table(field_name: &str, items: &[serde_json::Value], cx: &App) -> AnyElement {
    let columns = array_table_columns(items);
    let col_width = px(148.);
    let row_count = items.len();

    let header_cells: Vec<AnyElement> = std::iter::once(
        div()
            .w(px(46.))
            .flex_shrink_0()
            .px_2()
            .py_1p5()
            .text_xs()
            .font_semibold()
            .text_color(cx.theme().muted_foreground)
            .child("#")
            .into_any_element(),
    )
    .chain(columns.iter().map(|col| {
        div()
            .w(col_width)
            .flex_shrink_0()
            .px_2()
            .py_1p5()
            .text_xs()
            .font_semibold()
            .text_color(cx.theme().foreground)
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(col.clone())
            .into_any_element()
    }))
    .collect();

    let data_rows: Vec<AnyElement> = items
        .iter()
        .take(200)
        .enumerate()
        .map(|(row_idx, item)| {
            let cells: Vec<AnyElement> = std::iter::once(
                div()
                    .w(px(46.))
                    .flex_shrink_0()
                    .px_2()
                    .py_1p5()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{}", row_idx + 1))
                    .into_any_element(),
            )
            .chain(columns.iter().map(|col| {
                let text = record_cell(item, col);
                div()
                    .w(col_width)
                    .flex_shrink_0()
                    .px_2()
                    .py_1p5()
                    .text_xs()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(if text.is_empty() { "—".into() } else { text })
                    .into_any_element()
            }))
            .collect();

            div()
                .flex()
                .items_center()
                .border_t_1()
                .border_color(cx.theme().border)
                .when(row_idx % 2 == 1, |this| {
                    this.bg(cx.theme().muted.opacity(0.4))
                })
                .children(cells)
                .into_any_element()
        })
        .collect();

    div()
        .mt_3()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .child(field_name.to_string()),
                )
                .child(
                    Tag::secondary()
                        .with_size(Size::XSmall)
                        .child(format!("{row_count} rows")),
                ),
        )
        .child(
            div()
                .id(format!("array-table-{field_name}"))
                .w_full()
                .overflow_x_scroll()
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius)
                .bg(cx.theme().background)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_full()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .bg(cx.theme().muted)
                                .children(header_cells),
                        )
                        .children(data_rows),
                ),
        )
        .into_any_element()
}

fn render_record_view(record: &serde_json::Value, cx: &App) -> Vec<AnyElement> {
    let mut elements: Vec<AnyElement> = Vec::new();
    let Some(map) = record.as_object() else {
        elements.push(div().text_sm().child(value_text(record)).into_any_element());
        return elements;
    };
    let confidence = map.get("_confidence").and_then(|v| v.as_object());

    let mut scalar_rows: Vec<AnyElement> = Vec::new();
    let mut array_tables: Vec<AnyElement> = Vec::new();
    let mut scalar_index = 0usize;

    for (key, value) in map {
        if key == "_confidence" {
            continue;
        }
        if let serde_json::Value::Array(items) = value {
            if !items.is_empty() && items.iter().all(|item| item.is_object()) {
                array_tables.push(render_array_table(key, items, cx));
                continue;
            }
        }
        let conf_badge = confidence
            .and_then(|levels| levels.get(key))
            .and_then(|level| level.as_str())
            .map(confidence_tag)
            .unwrap_or_else(|| {
                Tag::secondary()
                    .outline()
                    .with_size(Size::XSmall)
                    .child("—")
            });

        scalar_rows.push(
            div()
                .flex()
                .items_center()
                .gap_3()
                .px_3()
                .py_2()
                .border_t_1()
                .border_color(cx.theme().border)
                .when(scalar_index % 2 == 1, |this| {
                    this.bg(cx.theme().muted.opacity(0.35))
                })
                .child(
                    div()
                        .w(px(200.))
                        .flex_shrink_0()
                        .text_xs()
                        .font_semibold()
                        .font_family(cx.theme().mono_font_family.clone())
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(key.clone()),
                )
                .child(div().w(px(90.)).flex_shrink_0().child(conf_badge))
                .child(div().flex_1().min_w_0().text_sm().child(value_text(value)))
                .into_any_element(),
        );
        scalar_index += 1;
    }

    if !scalar_rows.is_empty() {
        elements.push(
            div()
                .w_full()
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius)
                .overflow_hidden()
                .bg(cx.theme().background)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px_3()
                        .py_1p5()
                        .bg(cx.theme().muted)
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().muted_foreground)
                        .child(div().w(px(200.)).flex_shrink_0().child("Field"))
                        .child(div().w(px(90.)).flex_shrink_0().child("Confidence"))
                        .child(div().flex_1().child("Value")),
                )
                .children(scalar_rows)
                .into_any_element(),
        );
    }

    elements.extend(array_tables);
    elements
}

fn confidence_counts(record: &serde_json::Value) -> (usize, usize, usize) {
    let Some(levels) = record
        .as_object()
        .and_then(|map| map.get("_confidence"))
        .and_then(|v| v.as_object())
    else {
        return (0, 0, 0);
    };
    let mut exact = 0usize;
    let mut heuristic = 0usize;
    let mut fuzzy = 0usize;
    for val in levels.values() {
        match val.as_str() {
            Some("exact") => exact += 1,
            Some("heuristic") => heuristic += 1,
            Some("fuzzy") => fuzzy += 1,
            _ => {}
        }
    }
    (exact, heuristic, fuzzy)
}

impl OptimusApp {
    fn render_status_tag(&self) -> Tag {
        match self.status_kind {
            StatusKind::Idle => Tag::secondary().with_size(Size::Small),
            StatusKind::Busy => Tag::info().with_size(Size::Small),
            StatusKind::Success => Tag::success().with_size(Size::Small),
            StatusKind::Warning => Tag::warning().with_size(Size::Small),
            StatusKind::Error => Tag::danger().with_size(Size::Small),
        }
        .child(truncate_chars(&self.status, 44))
    }

    pub(crate) fn render_header(&self, cx: &mut Context<Self>) -> Div {
        let is_dark = cx.theme().is_dark();
        let status_tag = self.render_status_tag();

        let llm_online = self.config.llm.provider_enabled;
        let provider_dot = if llm_online {
            cx.theme().success
        } else {
            cx.theme().warning
        };
        let llm_stats = self.llm_history.aggregate();
        let busy = self.busy;

        let top_bar = div()
            .h(px(56.))
            .px_4()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .bg(cx.theme().title_bar)
            .border_b_1()
            .border_color(cx.theme().title_bar_border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .child(
                        div()
                            .w(px(32.))
                            .h(px(32.))
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().primary.opacity(0.15))
                            .border_1()
                            .border_color(cx.theme().primary.opacity(0.35))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::Cpu).text_color(cx.theme().primary)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_sm()
                                    .font_bold()
                                    .text_color(cx.theme().foreground)
                                    .child("Optimus"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Spatial PDF → WASM Studio"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(busy, |this| {
                        this.child(Spinner::new().with_size(Size::Small))
                    })
                    .child(status_tag)
                    .child(
                        div()
                            .id("header-provider-pill")
                            .px_2p5()
                            .py_1()
                            .rounded(cx.theme().radius)
                            .bg(if llm_online {
                                cx.theme().secondary
                            } else {
                                cx.theme().warning.opacity(0.16)
                            })
                            .border_1()
                            .border_color(if llm_online {
                                cx.theme().border
                            } else {
                                cx.theme().warning.opacity(0.55)
                            })
                            .when(!busy, |this| {
                                this.cursor_pointer()
                                    .hover(|s| s.bg(cx.theme().accent))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings_open = true;
                                        cx.notify();
                                    }))
                            })
                            .when(busy, |this| this.opacity(0.6))
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(provider_dot))
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(if llm_online {
                                        cx.theme().foreground
                                    } else {
                                        warning_text_color(cx)
                                    })
                                    .max_w(px(230.))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(if llm_online {
                                        self.provider_label.clone()
                                    } else {
                                        "Offline · Configure API".to_string()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("header-session-cost-chip")
                            .px_2p5()
                            .py_1()
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().secondary)
                            .border_1()
                            .border_color(cx.theme().border)
                            .cursor_pointer()
                            .hover(|s| s.bg(cx.theme().accent))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_tab = 2;
                                cx.notify();
                            }))
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::Network)
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().foreground)
                                    .child(format!(
                                        "{} calls · {}¢",
                                        llm_stats.total_calls, llm_stats.total_cost_cents
                                    )),
                            ),
                    )
                    .child(
                        Button::new("header-theme-toggle")
                            .ghost()
                            .with_size(Size::Small)
                            .icon(if is_dark {
                                IconName::Sun
                            } else {
                                IconName::Moon
                            })
                            .label(if is_dark { "Light" } else { "Dark" })
                            .tooltip("Toggle Light / Dark theme")
                            .on_click(cx.listener(|_, _, window, cx| {
                                let next = if cx.theme().is_dark() {
                                    ThemeMode::Light
                                } else {
                                    ThemeMode::Dark
                                };
                                Theme::change(next, Some(window), cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("header-settings-btn")
                            .outline()
                            .with_size(Size::Small)
                            .icon(IconName::Settings)
                            .label("Settings")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_open = true;
                                cx.notify();
                            })),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .child(top_bar)
            .child(self.render_pipeline_stepper(cx))
    }

    fn render_pipeline_stepper(&self, cx: &mut Context<Self>) -> Div {
        let has_doc = !self.spans.is_empty();

        // Step 1: Document
        let step1_state = if has_doc {
            StepState::Completed
        } else if self.busy {
            StepState::Active
        } else {
            StepState::Pending
        };
        let step1_sub = if has_doc {
            let kind = self
                .classification
                .as_ref()
                .map(|c| c.pdf_type.as_str())
                .unwrap_or("pdf");
            format!("{} spans · {kind}", self.spans.len())
        } else {
            "Open a PDF".to_string()
        };

        // Step 2: Schema
        let schema_inferred_or_cached = has_doc
            && (self.schema_source == "Cached"
                || self.schema_source.starts_with("LLM")
                || self.schema_source == "Heuristic"
                || !self.schema_history.is_empty());
        let step2_state = if self.schema_error.is_some() {
            StepState::Error
        } else if self.busy && (self.status.contains("schema") || self.status.contains("Inferring"))
        {
            StepState::Active
        } else if schema_inferred_or_cached {
            StepState::Completed
        } else if has_doc {
            StepState::Active
        } else {
            StepState::Pending
        };
        let step2_sub = if self.schema_error.is_some() {
            "Inference failed".to_string()
        } else if !has_doc {
            "Waiting for PDF".to_string()
        } else {
            let fields = parse_schema_field_count(&self.schema_input.read(cx).value())
                .map(|n| format!(" · {n} fields"))
                .unwrap_or_default();
            format!("{}{fields}", self.schema_source)
        };

        // Step 3: Compile WASM
        let step3_state = if self.live_compile_stage.is_some() {
            StepState::Active
        } else if let Some(ref r) = self.compile_report {
            if r.succeeded {
                StepState::Completed
            } else {
                StepState::Error
            }
        } else if self.is_cached {
            StepState::Completed
        } else {
            StepState::Pending
        };
        let step3_sub = if let Some(ref stage) = self.live_compile_stage {
            truncate_chars(stage, 34)
        } else if let Some(ref r) = self.compile_report {
            if r.succeeded {
                format!("Compiled OK · {}", format_bytes(r.size_bytes))
            } else {
                "Compile Failed".to_string()
            }
        } else if self.is_cached {
            "Cached WASM ready".to_string()
        } else {
            "Pending".to_string()
        };

        // Step 4: Extract
        let step4_state = if !self.batch_results.is_empty() {
            let ok = self.batch_results.iter().filter(|e| e.success).count();
            if ok == self.batch_results.len() {
                StepState::Completed
            } else if ok > 0 {
                StepState::Active
            } else {
                StepState::Error
            }
        } else if self.record.is_some() {
            StepState::Completed
        } else if self.is_cached {
            StepState::Active
        } else {
            StepState::Pending
        };
        let step4_sub = if let Some(ref rec) = self.record {
            let fields = rec
                .as_object()
                .map(|m| m.keys().filter(|k| *k != "_confidence").count())
                .unwrap_or(0);
            format!("{fields} fields")
        } else if !self.batch_results.is_empty() {
            let ok = self.batch_results.iter().filter(|e| e.success).count();
            format!("Batch: {ok}/{}", self.batch_results.len())
        } else if self.is_cached {
            "Ready".to_string()
        } else {
            "Pending".to_string()
        };

        let connector = || {
            div()
                .flex_shrink_0()
                .text_color(cx.theme().muted_foreground)
                .child(IconName::ChevronRight)
        };

        div()
            .px_4()
            .py_2()
            .bg(cx.theme().secondary.opacity(0.65))
            .border_b_1()
            .border_color(cx.theme().border)
            .flex()
            .items_center()
            .gap_2()
            .child(
                render_pipeline_step(
                    "step-1-document",
                    "1",
                    "Document",
                    step1_sub,
                    step1_state,
                    cx,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.spans.is_empty() {
                        this.open_pdf(window, cx);
                    } else {
                        this.active_tab = 3;
                        cx.notify();
                    }
                })),
            )
            .child(connector())
            .child(
                render_pipeline_step("step-2-schema", "2", "Schema", step2_sub, step2_state, cx)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.spans.is_empty() {
                            this.open_pdf(window, cx);
                        } else if this.schema_source == "Default"
                            || this.schema_source == "Heuristic preview"
                        {
                            this.infer_schema(window, cx);
                        } else if !this.schema_history.is_empty() {
                            this.schema_history_open = !this.schema_history_open;
                            cx.notify();
                        } else {
                            this.infer_schema(window, cx);
                        }
                    })),
            )
            .child(connector())
            .child(
                render_pipeline_step(
                    "step-3-compile",
                    "3",
                    "Compile WASM",
                    step3_sub,
                    step3_state,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.active_tab = 1;
                    cx.notify();
                })),
            )
            .child(connector())
            .child(
                render_pipeline_step("step-4-extract", "4", "Extract", step4_sub, step4_state, cx)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_tab = 0;
                        cx.notify();
                    })),
            )
    }

    pub(crate) fn render_left_rail(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let doc_name = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("No document loaded")
            .to_string();
        let full_path = self
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        let has_doc = !self.spans.is_empty();
        let can_compile = has_doc && !self.layout_id.is_empty();
        let can_extract = !self.layout_id.is_empty() && self.is_cached;
        let llm_online = self.config.llm.provider_enabled;
        let schema_field_count = parse_schema_field_count(&self.schema_input.read(cx).value());

        let pdf_type_tag = match self.classification.as_ref() {
            Some(c) => Tag::info()
                .outline()
                .with_size(Size::XSmall)
                .child(c.pdf_type.as_str().to_string()),
            None => Tag::secondary().with_size(Size::XSmall).child("—"),
        };

        let quality_tag = match self.quality.as_ref() {
            Some(q) if q.has_encoding_issues => Tag::warning()
                .with_size(Size::XSmall)
                .child(format!("OCR ({:?})", q.pages_needing_ocr)),
            Some(_) => match self.classification.as_ref() {
                Some(c) if c.ocr_recommended => Tag::warning().with_size(Size::XSmall).child("OCR"),
                _ => Tag::success().with_size(Size::XSmall).child("clean"),
            },
            None => Tag::secondary().with_size(Size::XSmall).child("—"),
        };

        let cache_tag = if self.layout_id.is_empty() {
            Tag::secondary().with_size(Size::XSmall).child("—")
        } else if self.is_cached {
            Tag::success().with_size(Size::XSmall).child("cached")
        } else {
            Tag::secondary().with_size(Size::XSmall).child("new")
        };

        let meta_cell = |label: &str, value: AnyElement| {
            div()
                .flex_1()
                .min_w(px(120.))
                .px_2()
                .py_1p5()
                .rounded(cx.theme().radius)
                .bg(cx.theme().secondary.opacity(0.6))
                .border_1()
                .border_color(cx.theme().border)
                .flex()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(label.to_string()),
                )
                .child(value)
        };

        let recent_rows: Vec<AnyElement> = self
            .recent
            .iter()
            .take(5)
            .enumerate()
            .map(|(index, path)| {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("?")
                    .to_string();
                let parent = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                let path_clone = path.clone();
                let busy = self.busy;
                div()
                    .id(format!("rail-recent-{index}"))
                    .px_2()
                    .py_1()
                    .rounded(cx.theme().radius)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .when(!busy, |this| {
                        this.cursor_pointer()
                            .hover(|s| s.bg(cx.theme().sidebar_accent))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.load_document(path_clone.clone(), window, cx)
                            }))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .flex_1()
                            .child(
                                Icon::new(IconName::File).text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .child(name),
                            ),
                    )
                    .when(!parent.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(parent),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        let history_rows: Vec<AnyElement> = self
            .schema_history
            .iter()
            .map(|attempt| {
                let idx = attempt.index;
                let temp_text = attempt
                    .temperature
                    .map(|t| format!("T={t:.2}"))
                    .unwrap_or_else(|| "T=—".to_string());
                div()
                    .p_2()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().secondary.opacity(0.65))
                    .border_1()
                    .border_color(cx.theme().border)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_bold()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .child(format!("#{idx}")),
                                    )
                                    .child(
                                        Tag::info()
                                            .outline()
                                            .with_size(Size::XSmall)
                                            .child(attempt.mode_label.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .child(attempt.source_label.clone()),
                                    ),
                            )
                            .child(
                                Button::new(format!("schema-history-use-{idx}"))
                                    .primary()
                                    .outline()
                                    .with_size(Size::XSmall)
                                    .label("Use")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.apply_schema_from_history(idx, window, cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().foreground)
                            .child(attempt.diff_summary.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(temp_text)
                            .child(format!("{} tok", attempt.tokens_summary))
                            .child(format!("{}¢", attempt.cost_cents)),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .id("left-rail")
            .w(px(430.))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .overflow_y_scroll()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .p_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    // 1. Workflow Actions Card
                    .child(
                        sidebar_card_div(cx)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(section_title("WORKFLOW ACTIONS", cx))
                            .child(
                                Button::new("rail-open-pdf")
                                    .primary()
                                    .with_size(Size::Small)
                                    .icon(IconName::FolderOpen)
                                    .label("Open PDF")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_pdf(window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .child(
                                        Button::new("rail-action-infer")
                                            .outline()
                                            .with_size(Size::Small)
                                            .icon(IconName::Bot)
                                            .label("Infer Schema")
                                            .disabled(self.busy || !has_doc)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.infer_schema(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("rail-action-variant")
                                            .outline()
                                            .with_size(Size::Small)
                                            .icon(IconName::RefreshCw)
                                            .label("Variant")
                                            .disabled(self.busy || !has_doc || !llm_online)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.infer_schema_variant(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("rail-action-compile")
                                            .outline()
                                            .with_size(Size::Small)
                                            .icon(IconName::SquareTerminal)
                                            .label("Compile")
                                            .disabled(self.busy || !can_compile)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.compile(cx)),
                                            ),
                                    )
                                    .child(
                                        Button::new("rail-action-extract")
                                            .outline()
                                            .with_size(Size::Small)
                                            .icon(IconName::Play)
                                            .label("Extract")
                                            .disabled(self.busy || !can_extract)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.extract(cx)),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_1p5()
                                    .child(
                                        Button::new("rail-batch-pdfs")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::FileText)
                                            .label("Batch PDFs")
                                            .disabled(self.busy)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.open_batch(cx)),
                                            ),
                                    )
                                    .child(if self.confirm_clear_cache {
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new("rail-clear-confirm")
                                                    .danger()
                                                    .with_size(Size::XSmall)
                                                    .icon(IconName::Delete)
                                                    .label("Confirm Clear?")
                                                    .disabled(self.busy)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.clear_cache(cx)
                                                    })),
                                            )
                                            .child(
                                                Button::new("rail-clear-cancel")
                                                    .ghost()
                                                    .with_size(Size::XSmall)
                                                    .label("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_clear_cache = false;
                                                        cx.notify();
                                                    })),
                                            )
                                            .into_any_element()
                                    } else {
                                        Button::new("rail-clear-cache")
                                            .danger()
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Delete)
                                            .label("Clear Cache")
                                            .disabled(self.busy)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_clear_cache = true;
                                                cx.notify();
                                            }))
                                            .into_any_element()
                                    }),
                            ),
                    )
                    // 2. Document Card
                    .child(
                        sidebar_card_div(cx)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(section_title("DOCUMENT", cx))
                                    .child(cache_tag),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_semibold()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .child(doc_name),
                                    )
                                    .when(!full_path.is_empty(), |this| {
                                        this.child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .whitespace_nowrap()
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(full_path),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .child(meta_cell(
                                        "Layout",
                                        Tag::secondary()
                                            .outline()
                                            .with_size(Size::XSmall)
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .child(short_id(&self.layout_id))
                                            .into_any_element(),
                                    ))
                                    .child(meta_cell(
                                        "Spans",
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .child(self.spans.len().to_string())
                                            .into_any_element(),
                                    ))
                                    .child(meta_cell("Type", pdf_type_tag.into_any_element()))
                                    .child(meta_cell("Quality", quality_tag.into_any_element())),
                            )
                            .when(!recent_rows.is_empty(), |this| {
                                this.child(Separator::horizontal())
                                    .child(section_title("RECENT FILES", cx))
                                    .child(
                                        div()
                                            .id("rail-recent-scroll")
                                            .max_h(px(112.))
                                            .overflow_y_scroll()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .children(recent_rows),
                                    )
                            }),
                    )
                    // 3. Schema Studio Card
                    .child(
                        sidebar_card_div(cx)
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_1p5()
                                            .min_w_0()
                                            .child(section_title("SCHEMA STUDIO", cx))
                                            .child(schema_source_tag(&self.schema_source))
                                            .when_some(schema_field_count, |this, count| {
                                                this.child(
                                                    Tag::secondary()
                                                        .outline()
                                                        .with_size(Size::XSmall)
                                                        .child(format!("{count}f")),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new("studio-pretty-schema")
                                                    .ghost()
                                                    .with_size(Size::XSmall)
                                                    .label("Pretty")
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.pretty_format_schema(window, cx);
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("studio-heuristic-schema")
                                                    .ghost()
                                                    .with_size(Size::XSmall)
                                                    .label("Heuristic")
                                                    .disabled(self.busy || !has_doc)
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.use_heuristic_fallback(window, cx);
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("studio-history-toggle")
                                                    .outline()
                                                    .with_size(Size::XSmall)
                                                    .label(format!(
                                                        "History ({})",
                                                        self.schema_history.len()
                                                    ))
                                                    .disabled(self.schema_history.is_empty())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.schema_history_open =
                                                            !this.schema_history_open;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            )
                            .when(!llm_online, |this| {
                                this.child(
                                    div()
                                        .px_2p5()
                                        .py_1p5()
                                        .rounded(cx.theme().radius)
                                        .bg(cx.theme().warning.opacity(0.12))
                                        .border_1()
                                        .border_color(cx.theme().warning.opacity(0.4))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .min_w_0()
                                                .child(
                                                    Icon::new(IconName::TriangleAlert)
                                                        .text_color(cx.theme().warning),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(cx.theme().foreground)
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .text_ellipsis()
                                                        .whitespace_nowrap()
                                                        .child("Offline mode — API calls disabled"),
                                                ),
                                        )
                                        .child(
                                            Button::new("studio-configure-api")
                                                .outline()
                                                .with_size(Size::XSmall)
                                                .label("Configure API")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.settings_open = true;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                            })
                            .child(
                                Input::new(&self.schema_prompt_input)
                                    .h(px(32.))
                                    .cleanable(true),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div().flex_1().child(
                                            Button::new("studio-infer-schema")
                                                .primary()
                                                .outline()
                                                .with_size(Size::Small)
                                                .icon(IconName::Bot)
                                                .label("Infer Schema")
                                                .disabled(self.busy || !has_doc)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.infer_schema(window, cx);
                                                })),
                                        ),
                                    )
                                    .child(
                                        div().flex_1().child(
                                            Button::new("studio-infer-variant")
                                                .outline()
                                                .with_size(Size::Small)
                                                .icon(IconName::RefreshCw)
                                                .label("Infer Variant")
                                                .disabled(self.busy || !has_doc || !llm_online)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.infer_schema_variant(window, cx);
                                                })),
                                        ),
                                    ),
                            )
                            .when(
                                self.schema_history_open && !self.schema_history.is_empty(),
                                |this| {
                                    this.child(
                                        div()
                                            .id("schema-history-scroll")
                                            .max_h(px(160.))
                                            .overflow_y_scroll()
                                            .flex()
                                            .flex_col()
                                            .gap_1p5()
                                            .p_1p5()
                                            .rounded(cx.theme().radius)
                                            .bg(cx.theme().sidebar)
                                            .border_1()
                                            .border_color(cx.theme().border)
                                            .children(history_rows),
                                    )
                                },
                            )
                            .when_some(self.schema_error.clone(), |this, err| {
                                this.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1p5()
                                        .child(
                                            Alert::error("schema-error-alert", err)
                                                .title("LLM Schema Inference Failed")
                                                .with_size(Size::Small),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    Button::new("use-heuristic-fallback")
                                                        .secondary()
                                                        .with_size(Size::XSmall)
                                                        .label("Use Heuristic Fallback")
                                                        .disabled(!has_doc)
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.use_heuristic_fallback(
                                                                    window, cx,
                                                                )
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new("dismiss-schema-error")
                                                        .ghost()
                                                        .with_size(Size::XSmall)
                                                        .label("Dismiss")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.schema_error = None;
                                                            cx.notify();
                                                        })),
                                                ),
                                        ),
                                )
                            })
                            .child(Textarea::new(&self.schema_input).h(px(210.))),
                    ),
            )
    }

    fn render_status_strip(&self, cx: &mut Context<Self>) -> Option<Div> {
        let show = !self.spans.is_empty()
            || !self.source_code.is_empty()
            || self.compile_report.is_some()
            || self.live_compile_stage.is_some();
        if !show {
            return None;
        }

        let line_count = self.source_code.lines().count();
        let code_summary = if self.source_code.trim().is_empty() {
            "No code generated yet".to_string()
        } else {
            format!("{line_count} lines of Rust")
        };

        let (build_tag, build_detail, tint_bg, tint_border) =
            if let Some(ref stage) = self.live_compile_stage {
                (
                    Tag::info().with_size(Size::XSmall).child("Compiling"),
                    format!("Compiling: {stage}"),
                    cx.theme().info.opacity(0.08),
                    cx.theme().info.opacity(0.35),
                )
            } else if let Some(ref r) = self.compile_report {
                if r.succeeded {
                    (
                        Tag::success().with_size(Size::XSmall).child("OK"),
                        format!(
                            "Compiled OK ({}, {} compile, {} validate)",
                            format_bytes(r.size_bytes),
                            r.compile_attempts,
                            r.extraction_attempts
                        ),
                        cx.theme().success.opacity(0.08),
                        cx.theme().success.opacity(0.30),
                    )
                } else {
                    let short_err = r
                        .error
                        .as_deref()
                        .unwrap_or("See compiler output")
                        .lines()
                        .next()
                        .unwrap_or("See compiler output");
                    (
                        Tag::danger().with_size(Size::XSmall).child("ERR"),
                        format!("Compile Failed: {}", truncate_chars(short_err, 68)),
                        cx.theme().danger.opacity(0.08),
                        cx.theme().danger.opacity(0.35),
                    )
                }
            } else {
                (
                    Tag::secondary().with_size(Size::XSmall).child("Pending"),
                    "Not compiled yet".to_string(),
                    cx.theme().secondary.opacity(0.75),
                    cx.theme().border,
                )
            };

        Some(
            div()
                .px_4()
                .py_1p5()
                .bg(tint_bg)
                .border_b_1()
                .border_color(tint_border)
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .min_w_0()
                        .flex_1()
                        .child(build_tag)
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().foreground)
                                .child(code_summary),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("·"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().foreground)
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(build_detail),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .flex_shrink_0()
                        .child(
                            Button::new("strip-view-code")
                                .outline()
                                .with_size(Size::XSmall)
                                .icon(IconName::SquareTerminal)
                                .label("View Code")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.active_tab = 1;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("strip-compiler-log")
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::Info)
                                .label("Compiler Log")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.compiler_output_open = true;
                                    this.active_tab = 1;
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }

    pub(crate) fn render_workspace(&self, cx: &mut Context<Self>) -> Div {
        let code_badge = if self.live_compile_stage.is_some() {
            Some(
                Tag::info()
                    .with_size(Size::XSmall)
                    .child("…")
                    .into_any_element(),
            )
        } else {
            match (&self.compile_report, self.source_code.is_empty()) {
                (Some(r), _) if r.succeeded => Some(
                    Tag::success()
                        .with_size(Size::XSmall)
                        .child("OK")
                        .into_any_element(),
                ),
                (Some(_), _) => Some(
                    Tag::danger()
                        .with_size(Size::XSmall)
                        .child("ERR")
                        .into_any_element(),
                ),
                (None, false) => Some(
                    Tag::secondary()
                        .with_size(Size::XSmall)
                        .child("rs")
                        .into_any_element(),
                ),
                (None, true) => None,
            }
        };

        let log_badge = match &self.compile_report {
            Some(r) if !r.succeeded => Some(
                Tag::danger()
                    .with_size(Size::XSmall)
                    .child("ERR")
                    .into_any_element(),
            ),
            Some(_) => Some(
                Tag::success()
                    .with_size(Size::XSmall)
                    .child("OK")
                    .into_any_element(),
            ),
            None if !self.llm_calls.is_empty() => Some(
                Tag::secondary()
                    .with_size(Size::XSmall)
                    .child(self.llm_calls.len().to_string())
                    .into_any_element(),
            ),
            None => None,
        };

        let mut code_tab = Tab::new().label("Code & Compiler");
        if let Some(badge) = code_badge {
            code_tab = code_tab.suffix(badge);
        }

        let mut log_tab = Tab::new().label("Compile & API Log");
        if let Some(badge) = log_badge {
            log_tab = log_tab.suffix(badge);
        }

        let content: AnyElement = match self.active_tab {
            0 => self.render_results_tab(cx).into_any_element(),
            1 => self.render_code_tab(cx).into_any_element(),
            2 => self.render_logs_tab(cx).into_any_element(),
            3 => self.render_preview_tab(cx).into_any_element(),
            _ => self.render_grid_tab(cx).into_any_element(),
        };

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .child(
                div()
                    .px_4()
                    .pt_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        TabBar::new("workspace-tabs")
                            .underline()
                            .selected_index(self.active_tab)
                            .on_click(cx.listener(|this, ix, _, cx| {
                                this.active_tab = *ix;
                                cx.notify();
                            }))
                            .child(Tab::new().label("Results"))
                            .child(code_tab)
                            .child(log_tab)
                            .child(Tab::new().label("Layout Preview"))
                            .child(Tab::new().label("ASCII Grid")),
                    ),
            )
            .when_some(self.render_status_strip(cx), |this, strip| {
                this.child(strip)
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .flex()
                    .flex_col()
                    .child(content),
            )
    }

    fn render_welcome_hero(&self, cx: &mut Context<Self>) -> AnyElement {
        let step_card = |num: &str, title: &str, desc: &str, icon: IconName| {
            card_div(cx)
                .flex_1()
                .min_w(px(190.))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .w(px(26.))
                                .h(px(26.))
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().primary.opacity(0.14))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(icon).text_color(cx.theme().primary)),
                        )
                        .child(
                            Tag::secondary()
                                .outline()
                                .with_size(Size::XSmall)
                                .child(format!("Step {num}")),
                        ),
                )
                .child(div().text_sm().font_semibold().child(title.to_string()))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(desc.to_string()),
                )
        };

        let recent_cards: Vec<AnyElement> = self
            .recent
            .iter()
            .take(6)
            .enumerate()
            .map(|(idx, path)| {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("?")
                    .to_string();
                let full = path.display().to_string();
                let path_clone = path.clone();
                let busy = self.busy;
                div()
                    .id(format!("welcome-recent-{idx}"))
                    .px_3()
                    .py_2()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().background)
                    .border_1()
                    .border_color(cx.theme().border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .when(!busy, |this| {
                        this.cursor_pointer()
                            .hover(|s| s.bg(cx.theme().accent))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.load_document(path_clone.clone(), window, cx);
                            }))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .flex_1()
                            .child(Icon::new(IconName::FileText).text_color(cx.theme().primary))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .child(name),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .child(full),
                                    ),
                            ),
                    )
                    .child(Icon::new(IconName::ArrowRight).text_color(cx.theme().muted_foreground))
                    .into_any_element()
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap_4()
            .max_w(px(860.))
            .child(
                div()
                    .p_5()
                    .rounded(cx.theme().radius_lg)
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Tag::primary()
                                    .outline()
                                    .with_size(Size::XSmall)
                                    .child("Spatial PDF → WASM"),
                            )
                            .child(
                                Tag::secondary()
                                    .with_size(Size::XSmall)
                                    .child("Zero-LLM Cached Runtime"),
                            ),
                    )
                    .child(
                        div()
                            .text_xl()
                            .font_bold()
                            .child("Compile spatial PDF extractors once, run locally forever"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("Optimus turns PDF text coordinates into a spatial graph, infers and refines your target JSON schema, synthesizes Rust extraction code into sandboxed WebAssembly, and caches each layout for instant re-use."),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .pt_1()
                            .child(
                                Button::new("welcome-open-pdf")
                                    .primary()
                                    .with_size(Size::Medium)
                                    .icon(IconName::FolderOpen)
                                    .label("Open PDF")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_pdf(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("welcome-batch-pdfs")
                                    .outline()
                                    .with_size(Size::Medium)
                                    .icon(IconName::FileText)
                                    .label("Batch PDFs")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.open_batch(cx))),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(step_card(
                        "1",
                        "Open a PDF",
                        "Extract spatial text spans, build the layout fingerprint, and inspect the bounding-box preview or ASCII grid.",
                        IconName::FolderOpen,
                    ))
                    .child(step_card(
                        "2",
                        "Infer & Refine Schema",
                        "Use your LLM provider or heuristic fallback, explore alternative variants, and restore any prior schema from history.",
                        IconName::Bot,
                    ))
                    .child(step_card(
                        "3",
                        "Compile Rust → WASM & Extract",
                        "Inspect every compiler attempt, syntax-highlighted Rust code, and confidence-scored extraction output.",
                        IconName::SquareTerminal,
                    )),
            )
            .when(!recent_cards.is_empty(), |this| {
                this.child(
                    card_div(cx)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(section_title("RECENT DOCUMENTS", cx))
                        .child(div().flex().flex_col().gap_1p5().children(recent_cards)),
                )
            })
            .into_any_element()
    }

    fn render_batch_results(&self, cx: &mut Context<Self>) -> AnyElement {
        let total = self.batch_results.len();
        let ok_count = self.batch_results.iter().filter(|e| e.success).count();
        let fail_count = total - ok_count;
        let cached_count = self.batch_results.iter().filter(|e| e.cached).count();

        let cards: Vec<AnyElement> = self
            .batch_results
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let selected = self.selected_batch_index == Some(idx);
                let status_tag = if entry.success {
                    Tag::success().with_size(Size::XSmall).child("OK")
                } else {
                    Tag::danger().with_size(Size::XSmall).child("FAILED")
                };
                let make_compile_tag = || {
                    if entry.cached {
                        Tag::success().outline().with_size(Size::XSmall).child("Cached")
                    } else if let Some(ref rep) = entry.compile_report {
                        if rep.succeeded {
                            Tag::success()
                                .outline()
                                .with_size(Size::XSmall)
                                .child(format!("Compiled OK · {}", format_bytes(rep.size_bytes)))
                        } else {
                            Tag::danger().outline().with_size(Size::XSmall).child("Compile Failed")
                        }
                    } else {
                        Tag::secondary().outline().with_size(Size::XSmall).child("Not compiled")
                    }
                };

                let detail = entry
                    .error
                    .clone()
                    .or_else(|| {
                        entry.record.as_ref().map(|record| {
                            truncate_chars(&serde_json::to_string(record).unwrap_or_default(), 200)
                        })
                    })
                    .unwrap_or_default();

                let entry_code = entry.source_code.clone();
                let entry_report = entry.compile_report.clone();
                let has_json = entry.record.is_some();

                div()
                    .id(format!("batch-card-{idx}"))
                    .p_3()
                    .bg(if selected {
                        cx.theme().primary.opacity(0.06)
                    } else {
                        cx.theme().secondary
                    })
                    .border_1()
                    .border_color(if selected {
                        cx.theme().primary.opacity(0.55)
                    } else {
                        cx.theme().border
                    })
                    .rounded(cx.theme().radius_lg)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .id(format!("batch-card-header-{idx}"))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_batch_index = if this.selected_batch_index == Some(idx)
                                {
                                    None
                                } else {
                                    Some(idx)
                                };
                                cx.notify();
                            }))
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .min_w_0()
                                            .child(status_tag)
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .text_ellipsis()
                                                    .whitespace_nowrap()
                                                    .child(entry.file.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(make_compile_tag())
                                            .child(
                                                Tag::secondary()
                                                    .outline()
                                                    .with_size(Size::XSmall)
                                                    .font_family(cx.theme().mono_font_family.clone())
                                                    .child(short_id(&entry.layout_id)),
                                            )
                                            .child(
                                                Tag::secondary()
                                                    .with_size(Size::XSmall)
                                                    .child(format!("{} fields", entry.fields)),
                                            )
                                            .child(Icon::new(if selected {
                                                IconName::ChevronUp
                                            } else {
                                                IconName::ChevronDown
                                            })),
                                    ),
                            )
                            .when(!selected && !detail.is_empty(), |this| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_color(if entry.error.is_some() {
                                            cx.theme().danger
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .child(detail),
                                )
                            }),
                    )
                    .when(selected, |this| {
                        let code_for_view = entry_code.clone();
                        let report_for_view = entry_report.clone();
                        let code_for_copy = entry_code.clone();
                        let has_code = !entry.source_code.trim().is_empty();

                        this.child(Separator::horizontal()).child(
                            div()
                                .p_3()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().background)
                                .border_1()
                                .border_color(cx.theme().border)
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .items_center()
                                                .gap_2()
                                                .child(section_title("BATCH DOCUMENT INSPECTOR", cx))
                                                .child(make_compile_tag())
                                                .when_some(entry.compile_report.as_ref(), |d, rep| {
                                                    d.child(
                                                        div()
                                                            .text_xs()
                                                            .font_family(
                                                                cx.theme().mono_font_family.clone(),
                                                            )
                                                            .text_color(cx.theme().muted_foreground)
                                                            .child(format!(
                                                                "{} · {} compile · {} val · {}¢",
                                                                rep.model,
                                                                rep.compile_attempts,
                                                                rep.extraction_attempts,
                                                                rep.cost_cents
                                                            )),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    Button::new(format!("batch-view-code-{idx}"))
                                                        .primary()
                                                        .outline()
                                                        .with_size(Size::XSmall)
                                                        .icon(IconName::SquareTerminal)
                                                        .label("View Generated Rust")
                                                        .disabled(!has_code)
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.source_code =
                                                                    code_for_view.clone();
                                                                this.compile_report =
                                                                    report_for_view.clone();
                                                                this.selected_compile_attempt = None;
                                                                this.compiler_output_open = this
                                                                    .compile_report
                                                                    .as_ref()
                                                                    .is_some_and(|r| !r.succeeded);
                                                                this.active_tab = 1;
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new(format!("batch-copy-code-{idx}"))
                                                        .outline()
                                                        .with_size(Size::XSmall)
                                                        .icon(IconName::Copy)
                                                        .label("Copy Code")
                                                        .disabled(!has_code)
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.copy_to_clipboard(
                                                                    code_for_copy.clone(),
                                                                    "Copied batch Rust code to clipboard",
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                                .when(has_json, |b| {
                                                    b.child(
                                                        Button::new(format!("batch-copy-json-{idx}"))
                                                            .ghost()
                                                            .with_size(Size::XSmall)
                                                            .icon(IconName::Copy)
                                                            .label("Copy JSON")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    let json = this
                                                                        .batch_results
                                                                        .get(idx)
                                                                        .and_then(|e| e.record.as_ref())
                                                                        .and_then(|r| {
                                                                            serde_json::to_string_pretty(r).ok()
                                                                        })
                                                                        .unwrap_or_default();
                                                                    this.copy_to_clipboard(
                                                                        json,
                                                                        "Copied batch JSON record to clipboard",
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                }),
                                        ),
                                )
                                .when_some(entry.error.clone(), |d, err| {
                                    d.child(
                                        Alert::error(format!("batch-err-{idx}"), err)
                                            .title("Batch Entry Error")
                                            .with_size(Size::Small),
                                    )
                                })
                                .when_some(entry.record.as_ref(), |d, rec| {
                                    d.child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .children(render_record_view(rec, cx)),
                                    )
                                }),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(kpi_card("Files", total.to_string(), None, cx))
                    .child(kpi_card(
                        "Succeeded",
                        ok_count.to_string(),
                        Some(cx.theme().success),
                        cx,
                    ))
                    .child(kpi_card(
                        "Failed",
                        fail_count.to_string(),
                        (fail_count > 0).then_some(cx.theme().danger),
                        cx,
                    ))
                    .child(kpi_card(
                        "Cached",
                        cached_count.to_string(),
                        Some(cx.theme().info),
                        cx,
                    )),
            )
            .children(cards)
            .into_any_element()
    }

    fn render_results_tab(&self, cx: &mut Context<Self>) -> Div {
        let has_results = self.record.is_some() || !self.batch_results.is_empty();
        let title = if !self.batch_results.is_empty() {
            format!("Batch Results ({})", self.batch_results.len())
        } else {
            "Extraction Results".into()
        };

        let body: AnyElement = if !self.batch_results.is_empty() {
            self.render_batch_results(cx)
        } else if let Some(ref record) = self.record {
            let field_count = record
                .as_object()
                .map(|m| m.keys().filter(|k| *k != "_confidence").count())
                .unwrap_or(0);
            let (exact, heuristic, fuzzy) = confidence_counts(record);

            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(kpi_card(
                            "Extracted Fields",
                            field_count.to_string(),
                            None,
                            cx,
                        ))
                        .child(kpi_card("Layout ID", short_id(&self.layout_id), None, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(220.))
                                .px_3()
                                .py_2()
                                .bg(cx.theme().secondary)
                                .border_1()
                                .border_color(cx.theme().border)
                                .rounded(cx.theme().radius)
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("Confidence Breakdown"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Tag::success()
                                                .with_size(Size::XSmall)
                                                .child(format!("{exact} exact")),
                                        )
                                        .child(
                                            Tag::warning()
                                                .with_size(Size::XSmall)
                                                .child(format!("{heuristic} heuristic")),
                                        )
                                        .child(
                                            Tag::danger()
                                                .with_size(Size::XSmall)
                                                .child(format!("{fuzzy} fuzzy")),
                                        ),
                                ),
                        ),
                )
                .children(render_record_view(record, cx))
                .into_any_element()
        } else if self.spans.is_empty() {
            self.render_welcome_hero(cx)
        } else {
            EmptyState::new()
                .border_1()
                .header(
                    EmptyHeader::new()
                        .media(
                            EmptyMedia::new()
                                .with_variant(EmptyMediaVariant::Icon)
                                .child(IconName::FileText),
                        )
                        .title(EmptyTitle::new().child("Ready to extract"))
                        .description(EmptyDescription::new().child(if self.is_cached {
                            "This layout already has a cached WASM module. Click Extract to run it immediately."
                        } else {
                            "Review or infer the schema in the left rail, then click Compile and Extract."
                        })),
                )
                .into_any_element()
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_base().font_bold().child(title))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("results-copy-json")
                                    .outline()
                                    .with_size(Size::Small)
                                    .icon(IconName::Copy)
                                    .label("Copy JSON")
                                    .disabled(!has_results)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let payload = if !this.batch_results.is_empty() {
                                            let records: Vec<&serde_json::Value> = this
                                                .batch_results
                                                .iter()
                                                .filter_map(|e| e.record.as_ref())
                                                .collect();
                                            serde_json::to_string_pretty(&records)
                                                .unwrap_or_default()
                                        } else if let Some(ref rec) = this.record {
                                            serde_json::to_string_pretty(rec).unwrap_or_default()
                                        } else {
                                            String::new()
                                        };
                                        this.copy_to_clipboard(
                                            payload,
                                            "Copied JSON results to clipboard",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("results-export-csv")
                                    .primary()
                                    .with_size(Size::Small)
                                    .label("Export CSV")
                                    .disabled(self.busy || !has_results)
                                    .on_click(cx.listener(|this, _, _, cx| this.export_csv(cx))),
                            ),
                    ),
            )
            .child(
                div()
                    .id("results-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
    }

    fn render_code_tab(&self, cx: &mut Context<Self>) -> Div {
        let attempts: &[optimus_agent::CompileAttemptLog] =
            if !self.live_compile_attempts.is_empty() {
                &self.live_compile_attempts
            } else if let Some(ref r) = self.compile_report {
                &r.attempts
            } else {
                &[]
            };

        let selected_attempt = self
            .selected_compile_attempt
            .and_then(|idx| attempts.get(idx));

        let displayed_code = selected_attempt
            .and_then(|att| (!att.code_snapshot.trim().is_empty()).then_some(&att.code_snapshot))
            .unwrap_or(&self.source_code)
            .clone();
        let has_code = !displayed_code.trim().is_empty();
        let code_for_copy = displayed_code.clone();

        let status_tag = if self.live_compile_stage.is_some() {
            Tag::info().with_size(Size::Small).child("Compiling…")
        } else {
            match &self.compile_report {
                Some(r) if r.succeeded => {
                    Tag::success().with_size(Size::Small).child("Compiled OK")
                }
                Some(_) => Tag::danger().with_size(Size::Small).child("Compile Failed"),
                None => Tag::secondary()
                    .with_size(Size::Small)
                    .child("Not Compiled"),
            }
        };

        let model_tag = self
            .compile_report
            .as_ref()
            .map(|r| {
                Tag::info()
                    .outline()
                    .with_size(Size::Small)
                    .child(r.model.clone())
            })
            .unwrap_or_else(|| Tag::secondary().outline().with_size(Size::Small).child("—"));

        let metrics: AnyElement = if let Some(ref stage) = self.live_compile_stage {
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_xs()
                .text_color(cx.theme().info)
                .child(Spinner::new().with_size(Size::XSmall))
                .child(stage.clone())
                .into_any_element()
        } else if let Some(ref r) = self.compile_report {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_3()
                .text_xs()
                .font_family(cx.theme().mono_font_family.clone())
                .text_color(cx.theme().muted_foreground)
                .child(format!("WASM {}", format_bytes(r.size_bytes)))
                .child(format!("Compile {}", r.compile_attempts))
                .child(format!("Validate {}", r.extraction_attempts))
                .child(format!("Fixes {}", r.llm_fix_count))
                .child(format!("Cost {}¢", r.cost_cents))
                .into_any_element()
        } else {
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Run Compile to generate guest Rust extraction code")
                .into_any_element()
        };

        let can_recompile = !self.busy && !self.spans.is_empty() && !self.layout_id.is_empty();

        let attempt_pills: Vec<AnyElement> = if attempts.is_empty() {
            Vec::new()
        } else {
            let final_selected = self.selected_compile_attempt.is_none();
            let mut pills = vec![Button::new("attempt-pill-final")
                .with_size(Size::XSmall)
                .label("Final Code")
                .map(|b| {
                    if final_selected {
                        b.primary()
                    } else {
                        b.outline()
                    }
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.selected_compile_attempt = None;
                    cx.notify();
                }))
                .into_any_element()];

            for (idx, att) in attempts.iter().enumerate() {
                let is_sel = self.selected_compile_attempt == Some(idx);
                let outcome = if att.success { "PASS" } else { "FAIL" };
                let label = format!("#{} {} {outcome}", att.attempt, att.phase);
                let btn = Button::new(format!("attempt-pill-{idx}"))
                    .with_size(Size::XSmall)
                    .label(label);
                let btn = if is_sel {
                    btn.primary()
                } else if !att.success {
                    btn.danger().outline()
                } else {
                    btn.outline()
                };
                pills.push(
                    btn.on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_compile_attempt = Some(idx);
                        cx.notify();
                    }))
                    .into_any_element(),
                );
            }
            pills
        };

        let code_body: AnyElement = if has_code {
            // Virtualize syntax-highlighted rendering via `uniform_list` so only
            // visible code lines are tokenized per frame (keeps scrolling 60 FPS
            // even for large multi-table extractors).
            let code_arc: std::sync::Arc<str> = std::sync::Arc::from(displayed_code);
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            let mut line_start = 0usize;
            for (idx, b) in code_arc.as_bytes().iter().enumerate() {
                if *b == b'\n' {
                    let end = if idx > line_start && code_arc.as_bytes()[idx - 1] == b'\r' {
                        idx - 1
                    } else {
                        idx
                    };
                    ranges.push((line_start, end));
                    line_start = idx + 1;
                }
            }
            if line_start < code_arc.len() {
                ranges.push((line_start, code_arc.len()));
            }
            let ranges_arc = std::sync::Arc::new(ranges);
            let line_count = ranges_arc.len();

            div()
                .id("code-scroll")
                .flex_1()
                .min_h(px(160.))
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius)
                .bg(cx.theme().secondary)
                .overflow_hidden()
                .child(
                    uniform_list(
                        "code-lines-list",
                        line_count,
                        cx.processor(move |_this, range: std::ops::Range<usize>, _window, cx| {
                            let mono = cx.theme().mono_font_family.clone();
                            let border = cx.theme().border;
                            let muted_fg = cx.theme().muted_foreground;
                            let hover_bg = cx.theme().muted.opacity(0.45);
                            range
                                .filter_map(|idx| {
                                    let &(start, end) = ranges_arc.get(idx)?;
                                    let line = &code_arc[start..end];
                                    Some(
                                        div()
                                            .flex()
                                            .items_start()
                                            .min_w_full()
                                            .hover(move |s| s.bg(hover_bg))
                                            .child(
                                                div()
                                                    .w(px(48.))
                                                    .flex_shrink_0()
                                                    .px_2()
                                                    .py_0p5()
                                                    .border_r_1()
                                                    .border_color(border)
                                                    .text_right()
                                                    .text_xs()
                                                    .font_family(mono.clone())
                                                    .text_color(muted_fg)
                                                    .child((idx + 1).to_string()),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .px_3()
                                                    .py_0p5()
                                                    .child(render_highlighted_rust_line(line, cx)),
                                            ),
                                    )
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .size_full(),
                )
                .into_any_element()
        } else {
            EmptyState::new()
                .border_1()
                .header(
                    EmptyHeader::new()
                        .media(
                            EmptyMedia::new()
                                .with_variant(EmptyMediaVariant::Icon)
                                .child(IconName::SquareTerminal),
                        )
                        .title(EmptyTitle::new().child("No generated Rust code yet"))
                        .description(EmptyDescription::new().child(
                            "Click Compile (or open a cached PDF) to inspect the generated optimus-guest WASM extraction source.",
                        )),
                )
                .into_any_element()
        };

        let attempt_has_stderr = selected_attempt.is_some_and(|a| !a.stderr.trim().is_empty());
        let report_failed = self.compile_report.as_ref().is_some_and(|r| !r.succeeded);
        let show_compiler_drawer = self.compiler_output_open || attempt_has_stderr || report_failed;

        let compiler_output_text = selected_attempt
            .and_then(|a| (!a.stderr.trim().is_empty()).then(|| a.stderr.trim().to_string()))
            .or_else(|| {
                self.compile_report.as_ref().and_then(|r| {
                    if !r.last_stderr.trim().is_empty() {
                        Some(r.last_stderr.trim().to_string())
                    } else {
                        r.error.clone()
                    }
                })
            })
            .unwrap_or_else(|| "No compiler stderr recorded for this build.".to_string());
        let copy_output_text = compiler_output_text.clone();

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                card_div(cx)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(status_tag)
                            .child(model_tag)
                            .child(metrics),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Button::new("code-recompile")
                                    .outline()
                                    .with_size(Size::Small)
                                    .icon(IconName::RefreshCw)
                                    .label("Recompile")
                                    .disabled(!can_recompile)
                                    .on_click(cx.listener(|this, _, _, cx| this.compile(cx))),
                            )
                            .child(
                                Button::new("code-save-rs")
                                    .outline()
                                    .with_size(Size::Small)
                                    .icon(IconName::FileText)
                                    .label("Save .rs")
                                    .disabled(self.busy || self.source_code.trim().is_empty())
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.save_source_code(cx)),
                                    ),
                            )
                            .child(
                                Button::new("code-copy")
                                    .outline()
                                    .with_size(Size::Small)
                                    .icon(IconName::Copy)
                                    .label("Copy Code")
                                    .disabled(!has_code)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_to_clipboard(
                                            code_for_copy.clone(),
                                            "Copied generated Rust code to clipboard",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("code-toggle-compiler-output")
                                    .map(|b| {
                                        if self.compiler_output_open {
                                            b.primary().outline()
                                        } else {
                                            b.ghost()
                                        }
                                    })
                                    .with_size(Size::Small)
                                    .icon(IconName::SquareTerminal)
                                    .label("Compiler Output")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.compiler_output_open = !this.compiler_output_open;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .when(!attempt_pills.is_empty(), |this| {
                this.child(
                    div()
                        .id("code-attempt-switcher")
                        .w_full()
                        .overflow_x_scroll()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .children(attempt_pills),
                )
            })
            .child(code_body)
            .when(show_compiler_drawer, |this| {
                let drawer_is_err = selected_attempt.is_some_and(|a| !a.success) || report_failed;
                this.child(
                    div()
                        .p_3()
                        .rounded(cx.theme().radius_lg)
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(if drawer_is_err {
                            cx.theme().danger.opacity(0.45)
                        } else {
                            cx.theme().border
                        })
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(section_title("COMPILER & VALIDATION OUTPUT", cx))
                                        .when_some(selected_attempt, |d, att| {
                                            d.child(
                                                Tag::info()
                                                    .outline()
                                                    .with_size(Size::XSmall)
                                                    .child(format!(
                                                        "Attempt #{} · {}",
                                                        att.attempt, att.phase
                                                    )),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Button::new("compiler-output-copy")
                                                .outline()
                                                .with_size(Size::XSmall)
                                                .icon(IconName::Copy)
                                                .label("Copy Output")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.copy_to_clipboard(
                                                        copy_output_text.clone(),
                                                        "Copied compiler output to clipboard",
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .when(self.compiler_output_open, |d| {
                                            d.child(
                                                Button::new("compiler-output-hide")
                                                    .ghost()
                                                    .with_size(Size::XSmall)
                                                    .label("Hide")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.compiler_output_open = false;
                                                        cx.notify();
                                                    })),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .id("compiler-output-scroll")
                                .max_h(px(190.))
                                .overflow_y_scroll()
                                .overflow_x_scroll()
                                .p_2p5()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().background)
                                .border_1()
                                .border_color(cx.theme().border)
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(if drawer_is_err {
                                    cx.theme().danger
                                } else {
                                    cx.theme().foreground
                                })
                                .child(compiler_output_text),
                        ),
                )
            })
    }

    fn render_logs_tab(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let compile_alert: AnyElement = match &self.compile_report {
            Some(r) if r.succeeded => Alert::success(
                "compile-summary-alert",
                format!(
                    "Model {} · WASM {} · {} compile / {} validation attempts · {} LLM fixes · {}¢",
                    r.model,
                    format_bytes(r.size_bytes),
                    r.compile_attempts,
                    r.extraction_attempts,
                    r.llm_fix_count,
                    r.cost_cents
                ),
            )
            .title("Compilation Succeeded")
            .with_size(Size::Small)
            .into_any_element(),
            Some(r) => {
                let mut msg = r
                    .error
                    .clone()
                    .unwrap_or_else(|| "Compilation failed".into());
                if !r.last_stderr.trim().is_empty() {
                    msg.push_str("\n\n");
                    msg.push_str(r.last_stderr.trim());
                }
                Alert::error("compile-summary-alert", msg)
                    .title(format!("Compilation Failed (model {})", r.model))
                    .with_size(Size::Small)
                    .into_any_element()
            }
            None => Alert::info(
                "compile-summary-alert",
                "Run Compile on a loaded document to record cargo/rustc attempts and validation output.",
            )
            .title("No Compile Run Yet")
            .with_size(Size::Small)
            .into_any_element(),
        };

        let attempts: &[optimus_agent::CompileAttemptLog] =
            if !self.live_compile_attempts.is_empty() {
                &self.live_compile_attempts
            } else if let Some(ref r) = self.compile_report {
                &r.attempts
            } else {
                &[]
            };

        let attempt_cards: Vec<AnyElement> = attempts
            .iter()
            .enumerate()
            .map(|(idx, a)| {
                let status_tag = if a.success {
                    Tag::success().with_size(Size::XSmall).child("PASS")
                } else {
                    Tag::danger().with_size(Size::XSmall).child("FAIL")
                };
                card_div(cx)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .child(format!("Attempt #{}", a.attempt)),
                                    )
                                    .child(
                                        Tag::info()
                                            .outline()
                                            .with_size(Size::XSmall)
                                            .child(a.phase.clone()),
                                    )
                                    .child(status_tag),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!("{} ms", a.duration_ms)),
                                    )
                                    .child(
                                        Button::new(format!("log-inspect-attempt-{idx}"))
                                            .outline()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Eye)
                                            .label("Inspect Code")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.selected_compile_attempt = Some(idx);
                                                this.active_tab = 1;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .when(!a.stderr.trim().is_empty(), |this| {
                        this.child(
                            div()
                                .p_2()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().background)
                                .border_1()
                                .border_color(cx.theme().border)
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(if a.success {
                                    cx.theme().muted_foreground
                                } else {
                                    cx.theme().danger
                                })
                                .child(a.stderr.trim().to_string()),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        let llm_stats = self.llm_history.aggregate();
        let llm_rows: Vec<AnyElement> = self
            .llm_calls
            .iter()
            .take(50)
            .map(|rec| {
                let status_tag = if rec.success {
                    Tag::success().with_size(Size::XSmall).child("OK")
                } else {
                    Tag::danger().with_size(Size::XSmall).child("FAIL")
                };
                card_div(cx)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Tag::primary()
                                            .outline()
                                            .with_size(Size::XSmall)
                                            .child(rec.call_type.to_string()),
                                    )
                                    .child(status_tag)
                                    .child(div().text_xs().font_semibold().child(rec.model.clone()))
                                    .when_some(rec.temperature, |this, temp| {
                                        this.child(
                                            Tag::secondary()
                                                .outline()
                                                .with_size(Size::XSmall)
                                                .child(format!("temp {temp:.2}")),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "{} ms · {}→{} tok · {}¢",
                                        rec.latency_ms,
                                        rec.token_usage.input_tokens,
                                        rec.token_usage.output_tokens,
                                        rec.token_usage.estimated_cost_cents
                                    )),
                            ),
                    )
                    .when_some(rec.error_message.clone(), |this, err| {
                        this.child(
                            div()
                                .p_2()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().danger.opacity(0.08))
                                .border_1()
                                .border_color(cx.theme().danger.opacity(0.35))
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().danger)
                                .child(err),
                        )
                    })
                    .when_some(
                        rec.response_preview
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| truncate_chars(s, 360)),
                        |this, preview| {
                            this.child(
                                div()
                                    .p_2()
                                    .rounded(cx.theme().radius)
                                    .bg(cx.theme().background)
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().muted_foreground)
                                    .child(preview),
                            )
                        },
                    )
                    .into_any_element()
            })
            .collect();

        let activity_rows: Vec<AnyElement> = self
            .logs
            .iter()
            .rev()
            .take(200)
            .map(|line| {
                let is_err = line.contains("ERROR");
                let is_warn = !is_err && (line.contains("Warning") || line.contains("OCR"));
                let color = if is_err {
                    cx.theme().danger
                } else if is_warn {
                    warning_text_color(cx)
                } else {
                    cx.theme().foreground
                };
                div()
                    .py_0p5()
                    .when(is_warn, |this| {
                        this.px_1p5()
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().warning.opacity(0.14))
                    })
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(color)
                    .child(line.clone())
                    .into_any_element()
            })
            .collect();

        div()
            .id("logs-tab-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_4()
            .child(compile_alert)
            // LLM API KPI Cards
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(kpi_card(
                        "Total LLM Calls",
                        llm_stats.total_calls.to_string(),
                        None,
                        cx,
                    ))
                    .child(kpi_card(
                        "Success / Fail",
                        format!(
                            "{} / {}",
                            llm_stats.successful_calls, llm_stats.failed_calls
                        ),
                        Some(if llm_stats.failed_calls > 0 {
                            cx.theme().danger
                        } else {
                            cx.theme().success
                        }),
                        cx,
                    ))
                    .child(kpi_card(
                        "Tokens In / Out",
                        format!(
                            "{} / {}",
                            llm_stats.total_input_tokens, llm_stats.total_output_tokens
                        ),
                        None,
                        cx,
                    ))
                    .child(kpi_card(
                        "Total Cost",
                        format!("{}¢", llm_stats.total_cost_cents),
                        Some(cx.theme().primary),
                        cx,
                    ))
                    .child(kpi_card(
                        "Avg Latency",
                        format!("{:.0} ms", llm_stats.avg_latency_ms),
                        None,
                        cx,
                    )),
            )
            // Compile & Validation Attempts
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section_title(
                        &format!("COMPILE & VALIDATION ATTEMPTS ({})", attempt_cards.len()),
                        cx,
                    ))
                    .child(if attempt_cards.is_empty() {
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("No compile attempts recorded yet.")
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .children(attempt_cards)
                            .into_any_element()
                    }),
            )
            .child(Separator::horizontal())
            // LLM API Calls
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section_title(
                        &format!("LLM API CALLS ({})", llm_stats.total_calls),
                        cx,
                    ))
                    .child(if llm_rows.is_empty() {
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("No LLM API calls recorded yet.")
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .children(llm_rows)
                            .into_any_element()
                    }),
            )
            .child(Separator::horizontal())
            // Activity Log
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(section_title("ACTIVITY LOG", cx))
                            .child(
                                Button::new("clear-activity")
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .label("Clear")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.logs.clear();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(card_div(cx).flex().flex_col().gap_0p5().children(
                        if activity_rows.is_empty() {
                            vec![div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("Activity log cleared.")
                                .into_any_element()]
                        } else {
                            activity_rows
                        },
                    )),
            )
    }

    fn render_preview_tab(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut pages: Vec<u32> = self.spans.iter().filter_map(|span| span.page).collect();
        pages.sort_unstable();
        pages.dedup();
        let current = if pages.contains(&self.preview_page) {
            self.preview_page
        } else {
            pages.first().copied().unwrap_or(1)
        };

        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for span in self
            .spans
            .iter()
            .filter(|span| span.page.unwrap_or(1) == current)
        {
            min_x = min_x.min(span.x0);
            min_y = min_y.min(span.y0);
            max_x = max_x.max(span.x1);
            max_y = max_y.max(span.y1);
        }

        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_base().font_bold().child("Layout Preview"))
                    .child(
                        Tag::secondary()
                            .with_size(Size::Small)
                            .child(format!("Page {current}")),
                    ),
            )
            .child(
                div().flex().flex_wrap().gap_1().children(
                    pages
                        .iter()
                        .take(24)
                        .map(|&page| {
                            let btn = Button::new(format!("preview-page-{page}"))
                                .with_size(Size::XSmall)
                                .label(page.to_string());
                            let btn = if page == current {
                                btn.primary()
                            } else {
                                btn.secondary()
                            };
                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                this.preview_page = page;
                                this.preview_span = None;
                                cx.notify();
                            }))
                            .into_any_element()
                        })
                        .collect::<Vec<_>>(),
                ),
            );

        if self.spans.is_empty() || max_x <= min_x || max_y <= min_y {
            return div()
                .id("preview-empty")
                .size_full()
                .flex()
                .flex_col()
                .gap_3()
                .child(header)
                .child(
                    EmptyState::new()
                        .border_1()
                        .header(
                            EmptyHeader::new()
                                .media(
                                    EmptyMedia::new()
                                        .with_variant(EmptyMediaVariant::Icon)
                                        .child(IconName::Map),
                                )
                                .title(EmptyTitle::new().child("No spans to preview"))
                                .description(EmptyDescription::new().child(
                                    "Open a PDF to inspect bounding boxes, font sizes, and span coordinates.",
                                )),
                        ),
                );
        }

        const CANVAS_W: f32 = 740.0;
        const CANVAS_H: f32 = 400.0;
        let pad = 12.0;
        let page_w = (max_x - min_x).max(1.0);
        let page_h = (max_y - min_y).max(1.0);
        let scale = ((CANVAS_W - pad * 2.0) / page_w).min((CANVAS_H - pad * 2.0) / page_h);
        let offset_x = (CANVAS_W - page_w * scale) / 2.0;

        // Collect pre-projected page rects once; paint in a single GPU `canvas()`
        // pass and hit-test clicks directly against rects instead of creating
        // N interactive GPUI child elements per page.
        #[derive(Clone)]
        struct PreviewRect {
            span_idx: usize,
            left: f32,
            top: f32,
            width: f32,
            height: f32,
            selected: bool,
        }

        let rects: std::sync::Arc<Vec<PreviewRect>> = std::sync::Arc::new(
            self.spans
                .iter()
                .enumerate()
                .filter(|(_, span)| span.page.unwrap_or(1) == current)
                .map(|(index, span)| PreviewRect {
                    span_idx: index,
                    left: offset_x + (span.x0 - min_x) * scale,
                    top: pad + (max_y - span.y1) * scale,
                    width: ((span.x1 - span.x0) * scale).max(2.0),
                    height: ((span.y1 - span.y0) * scale).max(2.0),
                    selected: self.preview_span == Some(index),
                })
                .collect(),
        );
        let origin_cell = std::rc::Rc::new(std::cell::Cell::new(point(px(0.), px(0.))));
        let origin_for_canvas = origin_cell.clone();
        let origin_for_click = origin_cell;
        let rects_for_paint = rects.clone();
        let rects_for_click = rects;

        let preview_fill = cx.theme().primary.opacity(0.20);
        let preview_border = cx.theme().primary.opacity(0.60);
        let sel_fill = cx.theme().warning.opacity(0.42);
        let sel_border = cx.theme().warning;

        let span_canvas = canvas(
            move |bounds, _window, _cx| {
                origin_for_canvas.set(bounds.origin);
            },
            move |bounds, _, window, _cx| {
                for r in rects_for_paint.iter() {
                    let rect_bounds = Bounds::new(
                        point(bounds.origin.x + px(r.left), bounds.origin.y + px(r.top)),
                        size(px(r.width), px(r.height)),
                    );
                    let (bg, border) = if r.selected {
                        (sel_fill, sel_border)
                    } else {
                        (preview_fill, preview_border)
                    };
                    window.paint_quad(
                        fill(rect_bounds, bg)
                            .border_color(border)
                            .border_widths(Edges::all(px(1.))),
                    );
                }
            },
        )
        .size_full();

        let inspector: AnyElement = if let Some(span) =
            self.preview_span.and_then(|idx| self.spans.get(idx))
        {
            card_div(cx)
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(section_title("SELECTED SPAN", cx))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .when_some(span.page, |this, p| {
                                    this.child(
                                        Tag::secondary()
                                            .with_size(Size::XSmall)
                                            .child(format!("page {p}")),
                                    )
                                })
                                .when(span.is_bold, |this| {
                                    this.child(Tag::primary().with_size(Size::XSmall).child("bold"))
                                })
                                .when(span.is_italic, |this| {
                                    this.child(Tag::info().with_size(Size::XSmall).child("italic"))
                                }),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .child(format!("\"{}\"", span.text)),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_4()
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("x: {:.1} – {:.1}", span.x0, span.x1))
                        .child(format!("y: {:.1} – {:.1}", span.y0, span.y1))
                        .child(format!("font: {:.1} pt", span.font_size)),
                )
                .into_any_element()
        } else {
            card_div(cx)
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Click any span bounding box on the canvas to inspect its text, coordinates, and font style.")
                .into_any_element()
        };

        div()
            .id("preview-tab-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .overflow_x_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .min_w(px(CANVAS_W))
                    .child(header)
                    .child(
                        div()
                            .id("preview-canvas")
                            .relative()
                            .flex_shrink_0()
                            .w(px(CANVAS_W))
                            .h(px(CANVAS_H))
                            .overflow_hidden()
                            .cursor_pointer()
                            .bg(cx.theme().secondary)
                            .border_1()
                            .border_color(cx.theme().border)
                            .rounded(cx.theme().radius_lg)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    let origin = origin_for_click.get();
                                    let lx = f32::from(event.position.x - origin.x);
                                    let ly = f32::from(event.position.y - origin.y);
                                    if let Some(hit) = rects_for_click.iter().rev().find(|r| {
                                        lx >= r.left
                                            && lx <= r.left + r.width
                                            && ly >= r.top
                                            && ly <= r.top + r.height
                                    }) {
                                        this.preview_span = Some(hit.span_idx);
                                        this.preview_page = current;
                                        cx.notify();
                                    }
                                }),
                            )
                            .child(span_canvas),
                    )
                    .child(inspector),
            )
    }

    fn render_grid_tab(&self, cx: &mut Context<Self>) -> Div {
        let (char_count, over_cap) = grid_cap_status(&self.grid);
        let cap_tag = if over_cap {
            Tag::warning().with_size(Size::Small).child(format!(
                "{char_count} / {LLM_PROMPT_GRID_CAP} chars (capped on LLM prompt)"
            ))
        } else {
            Tag::success()
                .with_size(Size::Small)
                .child(format!("{char_count} / {LLM_PROMPT_GRID_CAP} chars"))
        };
        let grid_copy = self.grid.clone();
        let has_grid = !self.grid.is_empty();

        let body: AnyElement = if has_grid {
            div()
                .id("grid-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .overflow_x_scroll()
                .p_3()
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius)
                .bg(cx.theme().secondary)
                .child(
                    div()
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .whitespace_nowrap()
                        .child(self.grid.clone()),
                )
                .into_any_element()
        } else {
            EmptyState::new()
                .border_1()
                .header(
                    EmptyHeader::new()
                        .media(
                            EmptyMedia::new()
                                .with_variant(EmptyMediaVariant::Icon)
                                .child(IconName::LayoutDashboard),
                        )
                        .title(EmptyTitle::new().child("No ASCII grid generated"))
                        .description(EmptyDescription::new().child(
                            "Open a PDF to inspect the spatial ASCII grid sent to schema discovery.",
                        )),
                )
                .into_any_element()
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_base().font_bold().child("ASCII Spatial Grid"))
                            .child(cap_tag),
                    )
                    .child(
                        Button::new("copy-grid")
                            .outline()
                            .with_size(Size::Small)
                            .icon(IconName::Copy)
                            .label("Copy Grid")
                            .disabled(!has_grid)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_to_clipboard(
                                    grid_copy.clone(),
                                    "Copied ASCII grid to clipboard",
                                    cx,
                                );
                            })),
                    ),
            )
            .child(body)
    }

    pub(crate) fn render_settings(&self, cx: &mut Context<Self>) -> Div {
        let field = |label: &str, input: Input, hint: &str| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(Label::new(label.to_string()))
                .child(input)
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(hint.to_string()),
                )
        };

        let presets = [
            (
                "preset-openai",
                "OpenAI (gpt-4o-mini)",
                "https://api.openai.com/v1",
                "gpt-4o-mini",
            ),
            (
                "preset-opencode",
                "OpenCode Go",
                "https://opencode.ai/inference/go/openai/v1",
                "glm-5.3-flash",
            ),
            (
                "preset-deepseek",
                "DeepSeek",
                "https://api.deepseek.com/v1",
                "deepseek-chat",
            ),
            (
                "preset-ollama",
                "Local Ollama",
                "http://localhost:11434/v1",
                "qwen2.5-coder:14b",
            ),
        ];

        let preset_buttons: Vec<AnyElement> = presets
            .into_iter()
            .map(|(id, label, url, model)| {
                Button::new(id)
                    .outline()
                    .with_size(Size::XSmall)
                    .label(label)
                    .disabled(self.busy)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_settings_preset(url, model, window, cx);
                    }))
                    .into_any_element()
            })
            .collect();

        let cache_rows: Vec<AnyElement> = self
            .cache_entries
            .iter()
            .map(|entry| {
                let id = entry.id.clone();
                let short = short_id(&id);
                let snippet = truncate_chars(&entry.schema.replace(['\n', '\r'], " "), 90);
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .py_2()
                    .px_2p5()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        Tag::secondary()
                            .with_size(Size::XSmall)
                            .child(format!("v{}", entry.version)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .child(short),
                                    )
                                    .child(
                                        Tag::info()
                                            .outline()
                                            .with_size(Size::XSmall)
                                            .child(entry.model.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format_bytes(entry.wasm_bytes)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(snippet),
                            ),
                    )
                    .child(
                        Button::new(format!("delete-{id}"))
                            .danger()
                            .outline()
                            .with_size(Size::XSmall)
                            .label("Delete")
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.delete_cache_entry(&id, cx)),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                div()
                    .h(px(56.))
                    .px_4()
                    .flex()
                    .items_center()
                    .justify_between()
                    .bg(cx.theme().title_bar)
                    .border_b_1()
                    .border_color(cx.theme().title_bar_border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Settings).text_color(cx.theme().primary))
                            .child(div().text_base().font_bold().child("Settings")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(self.busy, |this| {
                                this.child(Spinner::new().with_size(Size::Small))
                                    .child(self.render_status_tag())
                            })
                            .child(
                                Button::new("settings-back-top")
                                    .outline()
                                    .with_size(Size::Small)
                                    .icon(IconName::Undo2)
                                    .label("Back to Workspace")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings_open = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("settings-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_6()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(760.))
                            .mx_auto()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(
                                card_div(cx)
                                    .flex()
                                    .flex_col()
                                    .gap_3()
                                    .child(section_title("LLM PROVIDER CONFIGURATION", cx))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child("Quick Provider Presets"),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_wrap()
                                                    .gap_1p5()
                                                    .children(preset_buttons),
                                            ),
                                    )
                                    .child(field(
                                        "API key",
                                        Input::new(&self.api_key_input).h(px(34.)).mask_toggle(),
                                        "Stored in {cache}/config.json. Leave blank to use OPTIMUS_LLM_API_KEY or optimus.toml.",
                                    ))
                                    .child(field(
                                        "Base URL",
                                        Input::new(&self.base_url_input).h(px(34.)),
                                        "OpenAI-compatible endpoint. OpenCode Go: https://opencode.ai/inference/go/openai/v1",
                                    ))
                                    .child(field(
                                        "Model",
                                        Input::new(&self.model_input).h(px(34.)),
                                        "e.g. glm-5.3-flash, deepseek-chat, gpt-4o-mini",
                                    ))
                                    .child(
                                        div()
                                            .flex()
                                            .gap_3()
                                            .child(div().flex_1().child(field(
                                                "Max output tokens",
                                                Input::new(&self.max_tokens_input).h(px(34.)),
                                                "1–16384. Reasoning models need headroom (default 16384).",
                                            )))
                                            .child(div().flex_1().child(field(
                                                "Temperature",
                                                Input::new(&self.temperature_input).h(px(34.)),
                                                "0.0–2.0 (default 0.3). Lower values are more deterministic.",
                                            ))),
                                    )
                                    .when_some(self.connection_test_status.clone(), |this, res| {
                                        let alert = match res {
                                            Ok(msg) => {
                                                Alert::success("settings-connection-status", msg)
                                                    .title("Connection Test Succeeded")
                                                    .with_size(Size::Small)
                                            }
                                            Err(err) => {
                                                Alert::error("settings-connection-status", err)
                                                    .title("Connection Test Failed")
                                                    .with_size(Size::Small)
                                            }
                                        };
                                        this.child(alert)
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_2()
                                            .mt_2()
                                            .child(
                                                Button::new("settings-save")
                                                    .primary()
                                                    .with_size(Size::Small)
                                                    .icon(IconName::Check)
                                                    .label("Save Settings")
                                                    .disabled(self.busy)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.save_settings(cx)
                                                    })),
                                            )
                                            .child(
                                                Button::new("settings-test-connection")
                                                    .outline()
                                                    .with_size(Size::Small)
                                                    .icon(IconName::Network)
                                                    .label("Test Connection")
                                                    .disabled(self.busy)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.run_test_connection(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("settings-back")
                                                    .ghost()
                                                    .with_size(Size::Small)
                                                    .label("Back")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.settings_open = false;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                card_div(cx)
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(section_title(
                                                &format!(
                                                    "CACHED LAYOUTS ({})",
                                                    self.cache_entries.len()
                                                ),
                                                cx,
                                            ))
                                            .child(
                                                Button::new("cache-refresh")
                                                    .ghost()
                                                    .with_size(Size::XSmall)
                                                    .icon(IconName::RefreshCw)
                                                    .label("Refresh")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.refresh_cache();
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                    .child(if self.cache_entries.is_empty() {
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("No cached layouts yet")
                                            .into_any_element()
                                    } else {
                                        div()
                                            .id("cache-list")
                                            .max_h(px(260.))
                                            .overflow_y_scroll()
                                            .bg(cx.theme().background)
                                            .border_1()
                                            .border_color(cx.theme().border)
                                            .rounded(cx.theme().radius)
                                            .children(cache_rows)
                                            .into_any_element()
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!(
                                                "Cache directory: {}",
                                                self.cache_dir.display()
                                            )),
                                    ),
                            ),
                    ),
            )
    }
}
