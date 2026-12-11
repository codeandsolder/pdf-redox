use crate::{
    camera::Camera,
    config_editor::{Field, FieldKey, FieldValue, Preset},
    content_view::SearchDirection,
    hidden_review::HiddenFilter,
    report_view::ReportMode,
    state::{ComparisonMode, ObjectDetail, PayloadTool, State, Tab, object_name},
    worker::{RenderedPage, Side, StreamEncoding},
};
use pdf_redox::inspection::PaintKind;
use pdf_redox::{HiddenTextAction, config_schema::HIDDEN_CATEGORIES};
use std::path::PathBuf;
use yarugc_app::{
    AnyWidgetView, Color, WidgetView,
    core::fork,
    kurbo::{Affine, Axis, Rect, Size, Stroke},
    peniko::{Fill, ImageBrush},
    style::Style as _,
    view::{
        FlexExt, button, canvas, checkbox, flex_col, flex_row, label, portal, progress_bar, prose,
        resize_observer, sized_box, slider, split, task, text_button, text_input, virtual_scroll,
    },
    yarugc_widgets::{
        imaging::{ClipRef, Painter, record::Scene},
        layout::{AsUnit, Dim},
        parley::GenericFamily,
    },
};

type View = Box<AnyWidgetView<State>>;

const fn tint(kind: PaintKind) -> Color {
    let rgb = match kind {
        PaintKind::Vector => (40, 145, 245),
        PaintKind::Pattern => (150, 70, 220),
        PaintKind::Text => (20, 165, 90),
        PaintKind::InvisibleText => (235, 70, 125),
        PaintKind::Image => (240, 145, 25),
        PaintKind::Stencil => (220, 95, 40),
        PaintKind::Clip => (120, 120, 140),
        PaintKind::Transparency => (120, 80, 190),
        PaintKind::MarkedContent => (0, 150, 160),
        PaintKind::Type3 => (90, 150, 60),
        PaintKind::Content => (145, 145, 160),
    };
    Color::from_rgb8(rgb.0, rgb.1, rgb.2)
}

const fn fill_rule(rule: pdf_redox::inspection::PaintFillRule) -> Fill {
    match rule {
        pdf_redox::inspection::PaintFillRule::NonZero => Fill::NonZero,
        pdf_redox::inspection::PaintFillRule::EvenOdd => Fill::EvenOdd,
    }
}

fn draw_overlays(
    state: &State,
    painter: &mut Painter<'_, Scene>,
    transform: Affine,
    rendered: &RenderedPage,
    side: Side,
    viewport: Rect,
) {
    let all = state.colors || state.geometry_only || state.bounds;
    let inspection = &rendered.inspection;
    let selected = if side == state.active {
        match state.tab {
            Tab::Paint | Tab::Content => state.selection.as_slice(),
            Tab::Objects => state
                .object
                .map_or(&[][..], |object| inspection.object_nodes(object)),
            _ => &[],
        }
    } else {
        &[]
    };
    if !all && selected.is_empty() {
        return;
    }
    let visible = transform.inverse().transform_rect_bbox(viewport);
    // In ordinary raster mode there is no reason to walk the entire page
    // just to highlight one paint or the uses of one COS object.
    let visible_nodes;
    let candidates = if all {
        visible_nodes = inspection.overlay_nodes(visible, state.bounds, selected);
        visible_nodes.as_slice()
    } else {
        selected
    };
    for &id in candidates {
        let Some(node) = inspection.nodes.get(id) else {
            continue;
        };
        if !all && node.bounds.is_some_and(|bounds| !bounds.overlaps(visible)) {
            continue;
        }
        let selected = selected.binary_search(&id).is_ok();
        if node.kind == PaintKind::InvisibleText && !state.invisible && !selected {
            continue;
        }
        if (state.colors || state.geometry_only || selected) && (!node.kind.is_scope() || selected)
        {
            let color = if selected {
                Color::from_rgb8(255, 60, 130)
            } else {
                tint(node.kind)
            };
            let mut clips = 0;
            for &clip in node.clip_indices() {
                for shape in &rendered.inspection.nodes[clip].shapes {
                    painter.push_clip(
                        ClipRef::fill_with_rule(&shape.path, fill_rule(shape.rule))
                            .with_transform(transform),
                    );
                    clips += 1;
                }
            }
            for shape in &node.shapes {
                painter
                    .fill(
                        &shape.path,
                        color.multiply_alpha(if selected {
                            0.6
                        } else if state.geometry_only {
                            0.85
                        } else {
                            0.30
                        }),
                    )
                    .transform(transform)
                    .fill_rule(fill_rule(shape.rule))
                    .draw();
            }
            for _ in 0..clips {
                painter.pop_clip();
            }
        }
        if (selected || state.bounds)
            && let Some(bounds) = node.bounds
        {
            painter
                .stroke(
                    transform.transform_rect_bbox(bounds),
                    &Stroke::new(if selected { 2.0 } else { 0.75 }),
                    if selected {
                        Color::from_rgb8(255, 30, 110)
                    } else {
                        tint(node.kind)
                    },
                )
                .draw();
        }
    }
}

fn draw_tiles(
    painter: &mut Painter<'_, Scene>,
    transform: Affine,
    canvas_to_device: Affine,
    tiles: &[(crate::tiles::TileKey, ImageBrush)],
) {
    for (key, image) in tiles {
        let ownership = crate::tiles::display_rect(*key, transform, canvas_to_device);
        if ownership.width() > 0.0 && ownership.height() > 0.0 {
            painter
                .fill(ownership, image)
                .brush_transform(Some(transform * key.page_to_tile().inverse()))
                .draw();
        }
    }
}

fn draw_difference(state: &State, painter: &mut Painter<'_, Scene>, canvas_to_device: Affine) {
    let Some(viewport) = state.pane(state.active) else {
        return;
    };
    let Some(difference) = &state.difference else {
        return;
    };
    painter.with_fill_clip(viewport.rect, |painter| {
        let rect = viewport.transform.transform_rect_bbox(difference.extent);
        painter.with_fill_clip(rect, |painter| {
            draw_tiles(
                painter,
                viewport.transform,
                canvas_to_device,
                &difference.tiles,
            );
        });
        // The heatmap itself never includes forensic overlays. A distinct
        // outline indicates the selected paint without changing its colors.
        if matches!(state.tab, Tab::Paint | Tab::Content)
            && let Some(bounds) = state.pages[state.active.index()]
                .as_ref()
                .and_then(|page| page.inspection.nodes.get(state.selection?))
                .and_then(|node| node.bounds)
        {
            painter
                .stroke(
                    viewport.transform.transform_rect_bbox(bounds),
                    &Stroke::new(1.5),
                    Color::from_rgb8(130, 55, 215),
                )
                .draw();
        }
    });
}

fn draw(
    state: &mut State,
    scene: &mut Scene,
    size: Size,
    device_scale: f64,
    canvas_to_device: Affine,
) {
    if state.canvas_size != size || state.device_scale.to_bits() != device_scale.to_bits() {
        state.canvas_size = size;
        state.device_scale = device_scale;
        state.schedule();
    }
    let mut painter = Painter::new(scene);
    painter
        .fill(
            Rect::from_origin_size((0.0, 0.0), size),
            Color::from_rgb8(31, 35, 43),
        )
        .draw();
    if state.mode == ComparisonMode::Difference {
        draw_difference(state, &mut painter, canvas_to_device);
        return;
    }
    for side in [Side::Before, Side::After] {
        if state.mode == ComparisonMode::Single && side != state.active {
            continue;
        }
        let Some(viewport) = state.pane(side) else {
            continue;
        };
        painter.with_fill_clip(viewport.rect, |painter| {
            let Some(page) = &state.pages[side.index()] else {
                return;
            };
            let rect = viewport
                .transform
                .transform_rect_bbox(page.inspection.extent);
            painter.with_fill_clip(rect, |painter| {
                painter.fill(rect, Color::WHITE).draw();
                if !state.geometry_only {
                    draw_tiles(painter, viewport.transform, canvas_to_device, &page.tiles);
                }
                draw_overlays(
                    state,
                    painter,
                    viewport.transform,
                    page,
                    side,
                    viewport.rect,
                );
            });
        });
    }
    if state.mode == ComparisonMode::Split {
        painter
            .fill(
                Rect::new(
                    size.width / 2.0 - 1.0,
                    0.0,
                    size.width / 2.0 + 1.0,
                    size.height,
                ),
                Color::from_rgb8(100, 105, 115),
            )
            .draw();
    }
}

fn toolbar(s: &State) -> impl WidgetView<State> + use<> {
    let difference = s.mode == ComparisonMode::Difference;
    flex_col((
        flex_row((
            text_input(s.open_path.clone(), |s: &mut State, v| s.open_path = v).flex(1.0),
            text_button("Open before", |s: &mut State| {
                s.open(Side::Before, PathBuf::from(&s.open_path));
            })
            .disabled(s.busy || s.open_path.trim().is_empty()),
            text_button("Open after", |s: &mut State| {
                s.open(Side::After, PathBuf::from(&s.open_path));
            })
            .disabled(s.busy || s.open_path.trim().is_empty()),
            text_button("Optimize", State::optimize).disabled(s.busy || s.docs[0].is_none()),
        )),
        flex_row((
            label("Output"),
            text_input(s.save_path.clone(), |s: &mut State, v| s.save_path = v).flex(1.0),
            text_button("Save after", State::save)
                .disabled(s.busy || s.docs[1].is_none() || s.save_path.trim().is_empty()),
            checkbox("Config", s.show_config, |s: &mut State, v| {
                s.show_config = v;
            }),
            checkbox("Inspector", s.show_inspector, |s: &mut State, v| {
                s.show_inspector = v;
            }),
        )),
        flex_row((
            text_button("Previous", |s: &mut State| s.go(s.page.saturating_sub(1)))
                .disabled(s.page == 0),
            text_input(s.page_input.clone(), |s: &mut State, v| s.page_input = v)
                .on_enter(|s, value| {
                    s.page_input = value;
                    s.jump_to_page();
                })
                .width(64.px()),
            label(format!("/ {}", s.count())),
            text_button("Go", State::jump_to_page).disabled(s.count() == 0),
            text_button("Next", |s: &mut State| s.go(s.page + 1)).disabled(s.page + 1 >= s.count()),
            text_button("−", |s: &mut State| s.zoom(0.8)),
            label(format!("{:.0}% fit", s.camera.zoom * 100.0)),
            text_button("+", |s: &mut State| s.zoom(1.25)),
            text_button("Fit", |s: &mut State| {
                s.camera = Camera::default();
                s.schedule();
            }),
            text_button("Fit paint", State::focus_selection)
                .disabled(s.selected_bounds().is_none()),
        )),
        flex_row((
            label("View"),
            text_button("Split", |s: &mut State| s.set_mode(ComparisonMode::Split))
                .disabled(s.mode == ComparisonMode::Split),
            text_button("Single", |s: &mut State| s.set_mode(ComparisonMode::Single))
                .disabled(s.mode == ComparisonMode::Single),
            text_button("Difference", |s: &mut State| {
                s.set_mode(ComparisonMode::Difference);
            })
            .disabled(s.mode == ComparisonMode::Difference),
            text_button("Before", |s: &mut State| s.set_side(Side::Before))
                .disabled(s.active == Side::Before),
            text_button("After", |s: &mut State| s.set_side(Side::After))
                .disabled(s.active == Side::After),
        )),
        flex_row((
            checkbox("Object colors", s.colors, |s: &mut State, v| s.colors = v)
                .disabled(difference),
            checkbox("Geometry only", s.geometry_only, State::set_geometry_only)
                .disabled(difference),
            checkbox("Bounds", s.bounds, |s: &mut State, v| s.bounds = v).disabled(difference),
            checkbox("Invisible text", s.invisible, |s: &mut State, v| {
                s.invisible = v;
            })
            .disabled(difference),
            checkbox(
                "Visible contribution",
                s.visible_pick,
                |s: &mut State, v| s.visible_pick = v,
            ),
            prose(if difference {
                "Drag / zoom · Click inspects the active side"
            } else {
                "Drag · Wheel · Click to inspect"
            })
            .flex(1.0),
        )),
    ))
    .gap(4.px())
}

fn humanize(key: &str) -> String {
    let mut name = key.replace('_', " ");
    if let Some(first) = name.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    name
}

fn numeric_input(key: FieldKey, value: String) -> View {
    text_input(value, move |s: &mut State, v| {
        s.config.number(key, v);
    })
    .boxed()
}

fn field_view(field: Field) -> View {
    let Field {
        meta,
        value,
        draft,
        error,
    } = field;
    let key = (meta.group, meta.key);
    let name = humanize(meta.key);
    let boolean = matches!(value, FieldValue::Bool(_));
    let control: View = match value {
        FieldValue::Bool(value) => checkbox(name.clone(), value, move |s: &mut State, v| {
            s.config.boolean(key, v);
        })
        .boxed(),
        FieldValue::Integer { value, min, max } if max <= 255 => flex_row((
            slider(
                f64::from(u8::try_from(min).unwrap_or(u8::MAX)),
                f64::from(u8::try_from(max).unwrap_or(u8::MAX)),
                f64::from(u8::try_from(value).unwrap_or(u8::MAX)),
                move |s: &mut State, v| {
                    s.config.number(key, format!("{v:.0}"));
                },
            )
            .step(1.0)
            .flex(1.0),
            numeric_input(key, draft.unwrap_or_else(|| value.to_string())).flex(0.45),
        ))
        .boxed(),
        FieldValue::Integer { value, .. } => {
            numeric_input(key, draft.unwrap_or_else(|| value.to_string()))
        }
        FieldValue::Nonnegative(value) => {
            numeric_input(key, draft.unwrap_or_else(|| value.to_string()))
        }
        FieldValue::OptionalPpi(value) => {
            let mut rows: Vec<View> = vec![
                checkbox(
                    "Override profile default",
                    value.is_some(),
                    move |s: &mut State, v| s.config.optional(key, v),
                )
                .boxed(),
            ];
            if let Some(value) = value {
                rows.push(numeric_input(
                    key,
                    draft.unwrap_or_else(|| value.to_string()),
                ));
            }
            flex_col(rows).boxed()
        }
        FieldValue::Choice { selected, choices } => flex_col(
            choices
                .iter()
                .enumerate()
                .map(|(index, &choice)| {
                    text_button(choice, move |s: &mut State| s.config.choice(key, index))
                        .disabled(index == selected)
                        .boxed()
                })
                .collect::<Vec<_>>(),
        )
        .boxed(),
        FieldValue::Categories(categories) => flex_col(
            HIDDEN_CATEGORIES
                .iter()
                .map(|&(category, label)| {
                    checkbox(
                        label,
                        categories.contains(&category),
                        move |s: &mut State, remove| s.config.category(category, remove),
                    )
                    .boxed()
                })
                .collect::<Vec<_>>(),
        )
        .boxed(),
        FieldValue::Overrides(count) => text_button(
            format!("Review findings ({count} overrides)"),
            |s: &mut State| s.review_hidden(),
        )
        .boxed(),
    };
    let mut rows = Vec::<View>::new();
    if !boolean {
        rows.push(label(name).boxed());
    }
    rows.push(control);
    if let Some(error) = error {
        rows.push(
            prose(error)
                .text_color(Color::from_rgb8(240, 90, 90))
                .boxed(),
        );
    }
    rows.push(prose(meta.description.trim().to_owned()).boxed());
    flex_col(rows).gap(2.px()).boxed()
}

fn config_panel(s: &State) -> impl WidgetView<State> + use<> {
    let mut presets = [
        ("Size", Preset::Size),
        ("Processing", Preset::Processing),
        ("Perceptual", Preset::Perceptual),
        ("Print", Preset::Print),
    ]
    .into_iter()
    .map(|(name, preset)| {
        text_button(name, move |s: &mut State| {
            s.config.preset(preset);
        })
        .boxed()
    })
    .collect::<Vec<_>>();
    let second_presets = presets.split_off(2);
    let mut fields: Vec<View> = vec![
        label("Settings JSON").boxed(),
        text_input(s.settings_path.clone(), |s: &mut State, path| {
            s.settings_path = path;
        })
        .boxed(),
        flex_row((
            text_button("Load", State::load_settings)
                .disabled(s.busy || s.settings_path.trim().is_empty())
                .flex(1.0),
            text_button("Save draft", |s: &mut State| s.save_settings(false))
                .disabled(s.busy || s.settings_path.trim().is_empty())
                .flex(1.0),
        ))
        .boxed(),
        text_button("Save result settings", |s: &mut State| {
            s.save_settings(true);
        })
        .disabled(s.busy || s.settings_path.trim().is_empty() || !s.has_result_config())
        .boxed(),
    ];
    let mut group = "";
    let mut all_fields = s.config.fields();
    all_fields.sort_by_key(|field| field.meta.group);
    let query = s.config_query.to_lowercase();
    for field in all_fields {
        if !query.is_empty()
            && !format!(
                "{} {} {}",
                field.meta.group,
                humanize(field.meta.key),
                field.meta.description
            )
            .to_lowercase()
            .contains(&query)
        {
            continue;
        }
        if group != field.meta.group {
            group = field.meta.group;
            fields.push(label(group).boxed());
        }
        fields.push(field_view(field));
    }
    flex_col((
        label("OPTIMIZER CONFIGURATION"),
        text_input(s.config_query.clone(), |s: &mut State, query| {
            s.config_query = query;
        }),
        flex_row(presets),
        flex_row(second_presets),
        text_button("Restore after settings", State::restore_result_config)
            .disabled(!s.can_restore_result_config()),
        portal(flex_col(fields).gap(5.px()).width(Dim::Stretch)).flex(1.0),
    ))
    .padding(6.px())
}

fn paint_row(s: &mut State, index: usize) -> View {
    let Some(&(id, depth)) = s.rows.get(index) else {
        return label("").boxed();
    };
    let Some(node) = s.pages[s.active.index()]
        .as_ref()
        .and_then(|p| p.inspection.nodes.get(id))
    else {
        return label("").boxed();
    };
    let indent = "  ".repeat(depth.min(12));
    let mark = if s.selection == Some(id) {
        "●"
    } else {
        "○"
    };
    let arrow = if s.collapsed.contains(&id) {
        "▸"
    } else {
        "▾"
    };
    flex_row((
        text_button(arrow, move |s: &mut State| s.toggle(id)).disabled(!node.kind.is_scope()),
        text_button(
            format!("{indent}{mark} {id} {:?}", node.kind),
            move |s: &mut State| s.select_paint(id, false),
        ),
        prose(node.label.clone())
            .text_color(tint(node.kind))
            .flex(1.0),
    ))
    .boxed()
}

fn object_row(s: &mut State, index: usize) -> View {
    let Some(&id) = s.object_rows.get(index) else {
        return label("").boxed();
    };
    text_button(
        format!(
            "{} {}",
            if s.object == Some(id) { "●" } else { "○" },
            object_name(id)
        ),
        move |s: &mut State| s.select_object_row(id),
    )
    .boxed()
}

fn detail_row(s: &mut State, index: usize) -> View {
    let Some(entry) = s.details.as_ref().and_then(|d| d.entries.get(index)) else {
        return label("").boxed();
    };
    let title = format!(
        "{}{}: {}",
        "  ".repeat(entry.depth.min(20)),
        entry.key,
        entry.value
    );
    if let Some(id) = entry.reference {
        text_button(title, move |s: &mut State| s.select_object(id)).boxed()
    } else {
        prose(title).boxed()
    }
}

fn backlink_row(s: &mut State, index: usize) -> View {
    let ObjectDetail::Backlinks(result) = &s.object_detail else {
        return label("").boxed();
    };
    let Some(&id) = result.owners.get(index) else {
        return label("").boxed();
    };
    text_button(object_name(id), move |s: &mut State| s.select_object(id)).boxed()
}

fn object_paint_use_row(s: &mut State, index: usize) -> View {
    let Some(&id) = s.object_paint_uses().get(index) else {
        return label("").boxed();
    };
    let (Some(object), Some(page)) = (s.object, s.pages[s.active.index()].as_ref()) else {
        return label("").boxed();
    };
    let Some(node) = page.inspection.nodes.get(id) else {
        return label("").boxed();
    };
    let side = s.active;
    let snapshot = std::sync::Arc::downgrade(&page.inspection);
    flex_col((
        text_button(format!("{id} · {:?}", node.kind), move |s: &mut State| {
            if let Some(inspection) = snapshot.upgrade() {
                s.reveal_object_paint_use(side, &inspection, object, id);
            }
        }),
        prose(node.label.clone()).text_color(tint(node.kind)),
    ))
    .gap(2.px())
    .boxed()
}

fn object_paint_uses_panel(s: &State) -> View {
    let count = s.object_paint_uses().len();
    let message = if s.pages[s.active.index()].is_none() {
        "Page inspection is not available.".to_owned()
    } else {
        format!("{count} paint/scope uses on page {}", s.page + 1)
    };
    flex_col((
        prose(message),
        (count != 0).then(|| prose("Select a use to reveal and fit its geometry.")),
        virtual_scroll(count, object_paint_use_row)
            .extent_revision(s.revision)
            .flex(1.0),
    ))
    .gap(4.px())
    .boxed()
}

fn byte_row(text: String, on_click: impl Fn(&mut State) + Send + Sync + 'static) -> View {
    button(
        label(text).font(GenericFamily::Monospace).text_size(12.0),
        on_click,
    )
    .boxed()
}

fn payload_row(s: &mut State, row: usize) -> View {
    let ObjectDetail::Payload(_, content) = &s.object_detail else {
        return label("").boxed();
    };
    byte_row(
        content.row(row).unwrap_or_default(),
        move |s: &mut State| {
            s.select_payload_row(row);
        },
    )
}

fn byte_search_progress(s: &State) -> Option<View> {
    s.byte_search_pending().then(|| {
        flex_row((
            prose("Searching bytes…").flex(1.0),
            text_button("Cancel", State::cancel_byte_search),
        ))
        .gap(3.px())
        .boxed()
    })
}

fn payload_tools(s: &State, empty: bool) -> Option<View> {
    Some(match s.payload_tool {
        PayloadTool::Browse => return None,
        PayloadTool::Find => flex_col((
            prose("Literal text or hex: bytes"),
            text_input(s.payload_query.clone(), State::set_payload_query).on_enter(|s, query| {
                s.set_payload_query(query);
                s.find_payload(SearchDirection::Forward);
            }),
            flex_row((
                text_button("Previous", |s: &mut State| {
                    s.find_payload(SearchDirection::Backward);
                })
                .disabled(s.payload_query.is_empty() || empty || s.byte_search_pending())
                .flex(1.0),
                text_button("Next", |s: &mut State| {
                    s.find_payload(SearchDirection::Forward);
                })
                .disabled(s.payload_query.is_empty() || empty || s.byte_search_pending())
                .flex(1.0),
            ))
            .gap(3.px()),
        ))
        .boxed(),
        PayloadTool::Offset => flex_col((
            prose("Decimal or 0x-prefixed offset"),
            flex_row((
                text_input(s.payload_offset.clone(), |s: &mut State, value| {
                    s.payload_offset = value;
                })
                .on_enter(|s, value| {
                    s.payload_offset = value;
                    s.jump_payload_offset();
                })
                .flex(1.0),
                text_button("Go", State::jump_payload_offset)
                    .disabled(s.payload_offset.trim().is_empty() || empty),
            ))
            .gap(3.px()),
        ))
        .boxed(),
        PayloadTool::Export => flex_col((
            text_input(s.payload_path.clone(), |s: &mut State, value| {
                s.payload_path = value;
            }),
            text_button("Save complete payload", State::save_payload)
                .disabled(s.busy || s.payload_path.trim().is_empty()),
        ))
        .boxed(),
    })
}

fn payload_panel(
    s: &State,
    encoding: StreamEncoding,
    content: &crate::content_view::ContentView<pdf_redox::ObjectId>,
) -> View {
    let tools = [
        ("Bytes", PayloadTool::Browse),
        ("Find", PayloadTool::Find),
        ("Offset", PayloadTool::Offset),
        ("Export", PayloadTool::Export),
    ]
    .into_iter()
    .map(|(name, tool)| {
        text_button(name, move |s: &mut State| s.payload_tool = tool)
            .disabled(s.payload_tool == tool)
            .flex(1.0)
    })
    .collect::<Vec<_>>();
    flex_col((
        prose(format!(
            "{} · {} bytes",
            encoding.label(),
            content.bytes.len()
        )),
        flex_row(tools).gap(3.px()),
        payload_tools(s, content.bytes.is_empty()),
        byte_search_progress(s),
        prose(content.selection_summary()),
        (content.bytes.is_empty()).then(|| prose("Empty stream.")),
        virtual_scroll(content.len(), payload_row)
            .jump_to(content.jump())
            .jump_revision(s.payload_jump_revision)
            .extent_revision(s.revision)
            .flex(1.0),
    ))
    .boxed()
}

fn object_detail_body(s: &State, entries: usize) -> View {
    match &s.object_detail {
        ObjectDetail::Fields => virtual_scroll(entries, detail_row)
            .extent_revision(s.revision)
            .boxed(),
        ObjectDetail::PaintUses => object_paint_uses_panel(s),
        ObjectDetail::LoadingBacklinks => {
            prose("Indexing incoming references in source objects…").boxed()
        }
        ObjectDetail::BacklinksFailed(error) => flex_col((
            prose(format!("Reference inspection failed: {error}")),
            text_button("Retry", State::show_backlinks),
        ))
        .boxed(),
        ObjectDetail::LoadingPayload(encoding) => {
            prose(format!("Loading {} stream bytes…", encoding.label())).boxed()
        }
        ObjectDetail::PayloadFailed(encoding, error) => {
            let encoding = *encoding;
            flex_col((
                prose(format!(
                    "{} stream inspection failed: {error}",
                    encoding.label()
                )),
                text_button("Retry", move |s: &mut State| s.show_payload(encoding)),
            ))
            .boxed()
        }
        ObjectDetail::Payload(encoding, content) => payload_panel(s, *encoding, content),
        ObjectDetail::Backlinks(result) => flex_col((
            prose(format!(
                "{} referring objects · {} examined objects",
                result.owners.len(),
                result.scanned
            )),
            (result.unreadable != 0).then(|| {
                prose(format!(
                    "{} unreadable objects · reference results may be incomplete",
                    result.unreadable
                ))
            }),
            (result.owners.is_empty()).then(|| prose("No incoming references found.")),
            virtual_scroll(result.owners.len(), backlink_row)
                .extent_revision(s.revision)
                .flex(1.0),
        ))
        .boxed(),
    }
}

fn cos_detail(s: &State) -> View {
    if let Some(d) = &s.details {
        return flex_col((
            prose(format!(
                "{} · {}{}",
                object_name(d.id),
                d.label,
                d.encoded_bytes
                    .map_or_else(String::new, |n| format!(" · {n} encoded bytes"))
            )),
            flex_row((
                text_button("Back to objects", State::close_object_detail)
                    .disabled(matches!(s.object_detail, ObjectDetail::Fields))
                    .flex(1.0),
                text_button("Incoming refs", State::show_backlinks)
                    .disabled(matches!(
                        s.object_detail,
                        ObjectDetail::LoadingBacklinks
                            | ObjectDetail::Backlinks(_)
                            | ObjectDetail::BacklinksFailed(_)
                    ))
                    .flex(1.0),
            ))
            .gap(3.px()),
            text_button(
                format!("Page uses ({})", s.object_paint_uses().len()),
                State::show_object_paint_uses,
            )
            .disabled(matches!(s.object_detail, ObjectDetail::PaintUses)),
            d.encoded_bytes.map(|_| {
                flex_row((
                    text_button("Encoded bytes", |s: &mut State| {
                        s.show_payload(StreamEncoding::Encoded);
                    })
                    .disabled(s.object_detail.encoding() == Some(StreamEncoding::Encoded))
                    .flex(1.0),
                    text_button("Decoded bytes", |s: &mut State| {
                        s.show_payload(StreamEncoding::Decoded);
                    })
                    .disabled(s.object_detail.encoding() == Some(StreamEncoding::Decoded))
                    .flex(1.0),
                ))
                .gap(3.px())
            }),
            object_detail_body(s, d.entries.len()).flex(1.0),
        ))
        .boxed();
    }
    s.object_error.as_ref().map_or_else(
        || {
            s.object.map_or_else(
                || label("Select a COS object").boxed(),
                |id| prose(format!("Loading {}…", object_name(id))).boxed(),
            )
        },
        |error| prose(format!("Object inspection failed: {error}")).boxed(),
    )
}

fn detail(s: &State) -> View {
    if s.tab == Tab::Objects {
        return cos_detail(s);
    }
    let Some(node) = s.pages[s.active.index()]
        .as_ref()
        .and_then(|p| s.selection.and_then(|id| p.inspection.nodes.get(id)))
    else {
        return prose("Select an object in the page or paint tree").boxed();
    };
    let mut items: Vec<View> = vec![
        prose(format!("{:?} · {}", node.kind, node.label)).boxed(),
        prose(format!("Bounds: {:?}", node.bounds)).boxed(),
        prose(format!("{} shapes", node.shapes.len())).boxed(),
    ];
    if let Some(id) = node.source {
        items.push(
            text_button(
                format!("Inspect source {}", object_name(id)),
                move |s: &mut State| s.select_object(id),
            )
            .boxed(),
        );
    }
    for &id in &node.resources {
        items.push(
            text_button(
                format!("Resource {}", object_name(id)),
                move |s: &mut State| s.select_object(id),
            )
            .boxed(),
        );
    }
    for position in &node.positions {
        let stream = position.stream;
        let span = position.operator.as_ref().map(|op| op.span.clone());
        let title = position.operator.as_ref().map_or_else(
            || format!("Decoded stream {stream}"),
            |op| {
                format!(
                    "Stream {stream} · operator {} · {}..{}",
                    op.index, op.span.start, op.span.end
                )
            },
        );
        items.push(
            text_button(title, move |s: &mut State| {
                s.show_content(stream, span.clone());
            })
            .boxed(),
        );
    }
    for origin in &node.origins {
        let label = format!(
            "{} · decoded bytes {}..{}",
            origin.object.map_or_else(
                || format!("Contents {:?}", origin.content_index),
                object_name
            ),
            origin.bytes.start,
            origin.bytes.end
        );
        if let Some(id) = origin.object {
            items.push(text_button(label, move |s: &mut State| s.select_object(id)).boxed());
        } else {
            items.push(prose(label).boxed());
        }
    }

    portal(flex_col(items).width(Dim::Stretch)).boxed()
}

fn hidden_row(s: &mut State, index: usize) -> View {
    let Some(&index) = s.hidden_review.rows.get(index) else {
        return label("").boxed();
    };
    let Some(finding) = s.hidden.get(index) else {
        return label("").boxed();
    };
    let id = finding.id.clone();
    let decision = s.config.override_for(&id);
    let action = s.config.hidden_policy().action_for(finding);
    let keep = id.clone();
    let remove = id.clone();
    let label_text = if finding.text.is_empty() {
        format!("Character codes: {}", finding.raw_hex)
    } else {
        finding.text.clone()
    };
    flex_col((
        text_button(
            format!("Page {} · {:?}", finding.page_number, finding.category),
            move |s: &mut State| s.reveal_hidden(index),
        ),
        prose(label_text),
        prose(format!(
            "{:?} · category confidence {:.0}%",
            finding.mechanism,
            finding.confidence * 100.0
        )),
        prose(format!(
            "Configured: {action:?} ({}) · recommended: {:?}",
            if decision.is_some() {
                "override"
            } else {
                "category policy"
            },
            finding.suggested_action
        )),
        finding.bounds.map(|bounds| {
            prose(format!(
                "PDF-space bounds: {:.2}, {:.2} – {:.2}, {:.2} pt · {:?}",
                bounds.x0, bounds.y0, bounds.x1, bounds.y1, finding.bounds_kind
            ))
        }),
        flex_row((
            text_button("Default", move |s: &mut State| {
                s.config.override_action(&id, None);
            })
            .disabled(decision.is_none()),
            text_button("Keep", move |s: &mut State| {
                s.config
                    .override_action(&keep, Some(HiddenTextAction::Keep));
            })
            .disabled(decision == Some(HiddenTextAction::Keep)),
            text_button("Remove", move |s: &mut State| {
                s.config
                    .override_action(&remove, Some(HiddenTextAction::Remove));
            })
            .disabled(decision == Some(HiddenTextAction::Remove)),
        )),
    ))
    .gap(3.px())
    .boxed()
}

fn hidden_panel(s: &State) -> View {
    if !s.hidden_scanned {
        return flex_col((
            prose(if s.docs[Side::Before.index()].is_none() {
                "Open an original PDF to analyze hidden text."
            } else {
                "Analyze the original PDF to review hidden-text findings."
            }),
            text_button("Analyze original", State::review_hidden)
                .disabled(s.busy || s.docs[Side::Before.index()].is_none()),
        ))
        .boxed();
    }
    if s.hidden.is_empty() {
        return prose("The analysis returned no hidden-text findings.").boxed();
    }
    let review = &s.hidden_review;
    let generation = review.generation;
    let counts = review.counts;
    let shown = review.rows.len();
    let filter_button = |name, filter| {
        text_button(name, move |s: &mut State| s.set_hidden_filter(filter))
            .disabled(review.filter == filter)
            .flex(1.0)
    };
    flex_col((
        prose(format!(
            "Configured: {} keep · {} remove",
            counts.keep, counts.remove
        )),
        prose(format!(
            "{} overrides · {} differ from recommendation",
            counts.overridden, counts.differs_from_recommendation
        )),
        flex_row((
            filter_button("All", HiddenFilter::All),
            filter_button("Keep", HiddenFilter::Configured(HiddenTextAction::Keep)),
            filter_button("Remove", HiddenFilter::Configured(HiddenTextAction::Remove)),
            filter_button("Overrides", HiddenFilter::Overridden),
        ))
        .gap(3.px()),
        label(format!("Apply to {shown} shown findings")),
        flex_row((
            text_button("Keep shown", move |s: &mut State| {
                s.override_shown_hidden(Some(HiddenTextAction::Keep), generation);
            })
            .disabled(shown == 0)
            .flex(1.0),
            text_button("Remove shown", move |s: &mut State| {
                s.override_shown_hidden(Some(HiddenTextAction::Remove), generation);
            })
            .disabled(shown == 0)
            .flex(1.0),
        ))
        .gap(3.px()),
        text_button("Reset shown to category policy", move |s: &mut State| {
            s.override_shown_hidden(None, generation);
        })
        .disabled(shown == 0),
        (shown == 0).then(|| prose("No findings match the selected filter.")),
        virtual_scroll(shown, hidden_row)
            .extent_revision(s.revision)
            .flex(1.0),
    ))
    .gap(3.px())
    .boxed()
}

fn source_occurrence_controls(s: &State) -> View {
    let (current, count) = s.source_occurrence();
    flex_row((
        text_button("Prev paint", |s: &mut State| {
            s.cycle_source_occurrence(SearchDirection::Backward);
        })
        .disabled(count <= 1)
        .flex(1.0),
        label(format!("{current}/{count}")),
        text_button("Next paint", |s: &mut State| {
            s.cycle_source_occurrence(SearchDirection::Forward);
        })
        .disabled(count <= 1)
        .flex(1.0),
    ))
    .gap(3.px())
    .boxed()
}

fn source_search_controls(s: &State) -> View {
    flex_col((
        text_input(s.query.clone(), State::set_source_query).on_enter(|s, query| {
            s.set_source_query(query);
            s.find_content(SearchDirection::Forward);
        }),
        flex_row((
            text_button("Find previous", |s: &mut State| {
                s.find_content(SearchDirection::Backward);
            })
            .disabled(s.query.is_empty() || s.content.is_none() || s.byte_search_pending())
            .flex(1.0),
            text_button("Find next", |s: &mut State| {
                s.find_content(SearchDirection::Forward);
            })
            .disabled(s.query.is_empty() || s.content.is_none() || s.byte_search_pending())
            .flex(1.0),
        ))
        .gap(4.px()),
        byte_search_progress(s),
        prose("Literal text or hex: bytes (e.g. hex: 42 49)"),
    ))
    .gap(3.px())
    .boxed()
}

fn content_panel(s: &State) -> View {
    let rows = s
        .content
        .as_ref()
        .map_or(0, crate::content_view::ContentView::len);
    let hex = s
        .content
        .as_ref()
        .is_some_and(crate::content_view::ContentView::hex);
    let streams = s.pages[s.active.index()]
        .as_ref()
        .map_or(&[][..], |p| p.inspection.contents.as_slice());
    let stream = s.content.as_ref().map_or(0, |content| content.stream);
    let stream_info = streams.get(stream).map_or_else(
        || "No decoded stream selected".to_owned(),
        |content| {
            format!(
                "{:?} · {} · {} bytes",
                content.source.kind,
                content
                    .source
                    .object
                    .map_or_else(|| "direct content".to_owned(), |id| object_name(id.into())),
                content.bytes().len()
            )
        },
    );
    flex_col((
        flex_row((
            text_button("Previous", move |s: &mut State| {
                s.browse_content(stream.saturating_sub(1));
            })
            .disabled(stream == 0),
            label(format!(
                "Stream {} / {}",
                if streams.is_empty() { 0 } else { stream + 1 },
                streams.len()
            )),
            text_button("Next", move |s: &mut State| s.browse_content(stream + 1))
                .disabled(stream + 1 >= streams.len()),
        )),
        prose(stream_info),
        source_search_controls(s),
        flex_row((
            checkbox("Hex bytes", hex, State::content_hex).disabled(
                !s.content
                    .as_ref()
                    .is_some_and(crate::content_view::ContentView::has_operators),
            ),
            checkbox(
                "All streams",
                s.source_all_streams,
                State::set_source_all_streams,
            )
            .disabled(streams.len() <= 1),
        ))
        .gap(4.px()),
        s.content
            .as_ref()
            .filter(|content| !content.has_index())
            .map(|_| {
                if s.content_index_pending() {
                    prose("Indexing instructions · byte view available").boxed()
                } else {
                    text_button("Retry instruction index", State::retry_content_index).boxed()
                }
            }),
        prose(s.content.as_ref().map_or_else(
            || "No byte selection".to_owned(),
            crate::content_view::ContentView::selection_summary,
        )),
        source_occurrence_controls(s),
        text_button("Reveal selected paint", |s: &mut State| {
            if let Some(id) = s.selection {
                s.select_paint(id, true);
            }
        })
        .disabled(s.selection.is_none()),
        virtual_scroll(rows, |s: &mut State, row| {
            byte_row(
                s.content
                    .as_ref()
                    .and_then(|content| content.row(row))
                    .unwrap_or_default(),
                move |s: &mut State| s.select_content_row(row),
            )
        })
        .jump_to(s.jump)
        .jump_revision(s.jump_revision)
        .extent_revision(s.revision)
        .flex(1.0),
    ))
    .boxed()
}

fn report_row(s: &mut State, row: usize) -> View {
    let (Some(report), Some(&index)) = (&s.report, s.report_rows.get(row)) else {
        return label("").boxed();
    };
    match s.report_mode {
        ReportMode::Metrics => {
            let Some(metric) = report.metrics.get(index) else {
                return label("").boxed();
            };
            flex_col((
                prose(metric.path.clone()),
                prose(metric.value.clone()).text_color(Color::from_rgb8(130, 180, 240)),
            ))
            .gap(2.px())
            .boxed()
        }
        ReportMode::Timings => {
            let Some(timing) = report.timings.get(index) else {
                return label("").boxed();
            };
            flex_col((
                flex_row((
                    prose(humanize(&timing.stage)).flex(1.0),
                    label(format!("{:.3} ms", timing.millis)),
                )),
                progress_bar(Some(timing.relative)),
            ))
            .gap(2.px())
            .boxed()
        }
        ReportMode::Json => prose(report.json.get(index).cloned().unwrap_or_default()).boxed(),
    }
}

fn report_panel(s: &State) -> View {
    let Some(report) = &s.report else {
        return prose("Run Optimize to generate a report for this comparison.").boxed();
    };
    let options: View = match s.report_mode {
        ReportMode::Metrics => checkbox("Include zero / false / empty values", s.report_include_inactive,
            State::set_report_include_inactive).boxed(),
        ReportMode::Timings => prose("Ranked by measured wall time; bars are relative to the slowest stage, not total elapsed time.").boxed(),
        ReportMode::Json => label("Complete structured report").boxed(),
    };
    flex_col((
        prose(format!(
            "Input: {} B · Output: {} B",
            report.input_bytes, report.output_bytes
        )),
        label(report.size_change()),
        text_input(s.report_path.clone(), |s: &mut State, path| {
            s.report_path = path;
        }),
        text_button("Save complete report JSON", State::save_report)
            .disabled(s.busy || s.report_path.trim().is_empty()),
        flex_row((
            text_button("Metrics", |s: &mut State| {
                s.set_report_mode(ReportMode::Metrics);
            })
            .disabled(s.report_mode == ReportMode::Metrics),
            text_button("Timings", |s: &mut State| {
                s.set_report_mode(ReportMode::Timings);
            })
            .disabled(s.report_mode == ReportMode::Timings),
            text_button("JSON", |s: &mut State| s.set_report_mode(ReportMode::Json))
                .disabled(s.report_mode == ReportMode::Json),
        )),
        options,
        virtual_scroll(s.report_rows.len(), report_row)
            .extent_revision(s.revision)
            .flex(1.0),
    ))
    .gap(4.px())
    .boxed()
}

fn object_navigation(s: &State) -> Option<View> {
    (s.tab == Tab::Objects).then(|| {
        flex_row((
            text_button("Back", State::previous_object)
                .disabled(!s.can_previous_object())
                .flex(1.0),
            text_button("Forward", State::next_object)
                .disabled(!s.can_next_object())
                .flex(1.0),
        ))
        .gap(4.px())
        .boxed()
    })
}

fn inspect_panel(s: &State) -> View {
    if s.tab == Tab::Objects && !matches!(s.object_detail, ObjectDetail::Fields) {
        return flex_col((
            label(format!("INSPECT · {:?} · COS", s.active)),
            cos_detail(s).flex(1.0),
        ))
        .padding(6.px())
        .boxed();
    }
    inspect_tabs(s)
}

fn inspect_tabs(s: &State) -> View {
    let list: View = match s.tab {
        Tab::Paint => virtual_scroll(s.rows.len(), paint_row)
            .jump_to(s.jump)
            .jump_revision(s.jump_revision)
            .extent_revision(s.revision)
            .boxed(),
        Tab::Objects => virtual_scroll(s.object_rows.len(), object_row)
            .jump_to(s.jump)
            .jump_revision(s.jump_revision)
            .extent_revision(s.revision)
            .boxed(),
        Tab::Content => content_panel(s),
        Tab::Hidden => hidden_panel(s),
        Tab::Report => report_panel(s),
    };
    let catalog = s.docs[s.active.index()].as_ref().map(|d| d.catalog);
    let dictionary_id = s.pages[s.active.index()]
        .as_ref()
        .and_then(|p| p.inspection.page_object);
    let content: View = if matches!(s.tab, Tab::Report | Tab::Hidden | Tab::Content) {
        list
    } else {
        split(list, detail(s))
            .split_axis(Axis::Vertical)
            .split_point(if s.tab == Tab::Objects { 0.4 } else { 0.6 })
            .boxed()
    };
    let filter: View = if s.tab == Tab::Content {
        label("Decoded page content").boxed()
    } else {
        let matches = match s.tab {
            Tab::Paint => s.rows.len(),
            Tab::Objects => s.object_rows.len(),
            Tab::Hidden => s.hidden_review.rows.len(),
            Tab::Report => s.report_rows.len(),
            Tab::Content => 0,
        };
        flex_row((
            text_input(s.query.clone(), State::filter).flex(1.0),
            label(format!("{matches} rows")),
        ))
        .boxed()
    };
    flex_col((
        label(format!("INSPECT · {:?}", s.active)),
        flex_row((
            text_button("Paint", |s: &mut State| s.set_tab(Tab::Paint))
                .disabled(s.tab == Tab::Paint)
                .flex(1.0),
            text_button("COS", |s: &mut State| s.set_tab(Tab::Objects))
                .disabled(s.tab == Tab::Objects)
                .flex(1.0),
            text_button("Source", |s: &mut State| {
                s.browse_content(0);
            })
            .disabled(
                (s.tab == Tab::Content && s.content.is_some())
                    || s.pages[s.active.index()]
                        .as_ref()
                        .is_none_or(|p| p.inspection.contents.is_empty()),
            )
            .flex(1.0),
        ))
        .gap(4.px()),
        flex_row((
            text_button("Report", |s: &mut State| s.set_tab(Tab::Report))
                .disabled(s.tab == Tab::Report)
                .flex(1.0),
            text_button("Hidden", State::review_hidden)
                .disabled(s.tab == Tab::Hidden && s.hidden_scanned)
                .flex(1.0),
        ))
        .gap(4.px()),
        filter,
        flex_row((
            text_button("Catalog", move |s: &mut State| {
                if let Some(id) = catalog {
                    s.select_object(id);
                }
            })
            .disabled(catalog.is_none()),
            text_button("Page dictionary", move |s: &mut State| {
                if let Some(id) = dictionary_id {
                    s.select_object(id);
                }
            })
            .disabled(dictionary_id.is_none()),
        )),
        object_navigation(s),
        content.flex(1.0),
    ))
    .padding(6.px())
    .boxed()
}

fn swatch(name: String, color: Color) -> View {
    flex_row((
        sized_box(label(""))
            .fixed_width(12.px())
            .fixed_height(12.px())
            .background_color(color),
        prose(name).flex(1.0),
    ))
    .gap(4.px())
    .boxed()
}

fn color_legend(entries: impl IntoIterator<Item = (String, Color)>) -> View {
    flex_row(
        entries
            .into_iter()
            .map(|(name, color)| swatch(name, color).flex(1.0))
            .collect::<Vec<_>>(),
    )
    .gap(6.px())
    .boxed()
}

fn difference_footer(s: &State) -> impl WidgetView<State> + use<> {
    let summary = if !s.has_page(Side::Before) || !s.has_page(Side::After) {
        "Difference requires both pages at the current page number".to_owned()
    } else if s.render_pending() || s.busy {
        "Updating registered comparison…".to_owned()
    } else if let Some(difference) = &s.difference {
        let stats = &difference.stats;
        let overlap = if stats.compared == 0 {
            "no overlapping samples".to_owned()
        } else {
            format!(
                "{} / {} RGB pixels changed · max Δ {} / 255",
                stats.changed, stats.compared, stats.max_delta
            )
        };
        format!(
            "Loaded tiles: {overlap} · {} before-only · {} after-only",
            stats.before_only, stats.after_only
        )
    } else if s.render_errors().is_some() {
        "Comparison unavailable · see render diagnostics".to_owned()
    } else {
        "Comparison raster unavailable".to_owned()
    };
    let extents = s
        .docs
        .each_ref()
        .map(|doc| doc.as_ref().and_then(|doc| doc.pages.get(s.page)));
    let summary = if let [Some(before), Some(after)] = extents
        && before != after
    {
        format!(
            "{summary} · Page sizes: {:.2} × {:.2} → {:.2} × {:.2} pt",
            before.width, before.height, after.width, after.height
        )
    } else {
        summary
    };
    flex_col((
        color_legend([
            ("Equal".to_owned(), Color::from_rgb8(210, 210, 210)),
            ("Changed".to_owned(), Color::from_rgb8(255, 75, 75)),
            ("Before only".to_owned(), Color::from_rgb8(45, 115, 255)),
            ("After only".to_owned(), Color::from_rgb8(255, 145, 30)),
        ]),
        prose(summary),
    ))
}

fn canvas_panel(s: &State) -> impl WidgetView<State> + use<> {
    let pane_title = |side: Side| {
        s.docs[side.index()].as_ref().map_or_else(
            || format!("{side:?} · not loaded"),
            |doc| {
                let name = doc
                    .path
                    .as_ref()
                    .and_then(|path| path.file_name())
                    .map_or_else(
                        || "Optimized result".to_owned(),
                        |name| name.to_string_lossy().into_owned(),
                    );
                if s.page >= doc.pages.len() {
                    format!("{side:?} · {name} · no page {}", s.page + 1)
                } else {
                    format!("{side:?} · {name}")
                }
            },
        )
    };
    let heading: View = if s.mode == ComparisonMode::Split {
        flex_row((
            label(pane_title(Side::Before)).flex(1.0),
            label(pane_title(Side::After)).flex(1.0),
        ))
        .boxed()
    } else if s.mode == ComparisonMode::Difference {
        label(format!("Difference · {:?}", s.active)).boxed()
    } else {
        label(pane_title(s.active)).boxed()
    };
    let mut diagnostics: Vec<View> = Vec::new();
    if let Some(errors) = s.render_errors() {
        for side in [Side::Before, Side::After] {
            if let Some(error) = &errors.pages[side.index()] {
                diagnostics.push(prose(format!("{side:?} render failed: {error}")).boxed());
            }
        }
        if let Some(error) = &errors.comparison {
            diagnostics.push(prose(format!("Comparison failed: {error}")).boxed());
        }
    }
    flex_col((
        flex_row((
            heading.flex(1.0),
            s.render_errors()
                .map(|_| text_button("Retry rendering", State::retry_render)),
        )),
        (!diagnostics.is_empty()).then(|| flex_col(diagnostics).gap(2.px())),
        canvas(|s: &mut State, ctx, scene, size| {
            let device_scale = ctx.scale_factor();
            draw(
                s,
                scene,
                size,
                device_scale,
                Affine::scale(device_scale) * ctx.window_transform(),
            );
        })
        .on_input(State::input)
        .flex(1.0),
    ))
    .padding(4.px())
}

/// Keep comparison statistics and legends out of the vertically constrained
/// canvas pane. The window-wide footer has room even when both sidebars are open.
fn workspace_footer(s: &State) -> View {
    if s.mode == ComparisonMode::Difference {
        difference_footer(s).boxed()
    } else if s.colors || s.geometry_only || s.bounds {
        color_legend(
            [
                PaintKind::Vector,
                PaintKind::Text,
                PaintKind::Image,
                PaintKind::Stencil,
                PaintKind::Pattern,
                PaintKind::InvisibleText,
            ]
            .into_iter()
            .map(|kind| (format!("{kind:?}"), tint(kind))),
        )
    } else {
        flex_col(Vec::<View>::new()).boxed()
    }
}

fn full_workspace(s: &State) -> View {
    let summary = [Side::Before, Side::After]
        .into_iter()
        .map(|side| {
            s.docs[side.index()].as_ref().map_or_else(
                || format!("{side:?}: —"),
                |d| {
                    format!(
                        "{side:?}: {} bytes · {} pages · {} objects",
                        d.bytes,
                        d.pages.len(),
                        d.objects.len()
                    )
                },
            )
        })
        .collect::<Vec<_>>()
        .join("  |  ");
    let center: View = if s.show_inspector {
        split(
            canvas_panel(s),
            resize_observer(State::resize_inspector, inspect_panel(s)),
        )
        .split_point(0.7)
        .min_lengths(180.px(), 270.px())
        .boxed()
    } else {
        canvas_panel(s).boxed()
    };
    let workspace: View = if s.show_config {
        split(config_panel(s), center)
            .split_point(0.2)
            .min_lengths(235.px(), 465.px())
            .boxed()
    } else {
        center
    };
    flex_col((
        toolbar(s),
        workspace.flex(1.0),
        workspace_footer(s),
        prose(summary),
        s.result_config_status().map(prose),
        prose(s.display_status()),
    ))
    .gap(5.px())
    .padding(6.px())
    .boxed()
}

fn compact_workspace(s: &State) -> View {
    flex_col((
        flex_row((
            text_button("Workspace", |s: &mut State| s.set_tab(Tab::Paint)),
            label("Inspect").flex(1.0),
            text_button("Before", |s: &mut State| s.set_side(Side::Before))
                .disabled(s.active == Side::Before || s.docs[0].is_none()),
            text_button("After", |s: &mut State| s.set_side(Side::After))
                .disabled(s.active == Side::After || s.docs[1].is_none()),
        ))
        .gap(4.px()),
        resize_observer(State::resize_inspector, inspect_panel(s)).flex(1.0),
        prose(s.display_status()),
    ))
    .gap(4.px())
    .padding(6.px())
    .boxed()
}

pub fn view(s: &mut State) -> impl WidgetView<State> + use<> {
    s.sync_hidden_review();
    let workspace = if s.compact_inspection() {
        compact_workspace(s)
    } else {
        full_workspace(s)
    };
    fork(
        resize_observer(State::resize_window, workspace),
        task(
            &s.runtime,
            |proxy, s: &mut State| {
                let replies = s.replies.take();
                async move {
                    if let Some(mut replies) = replies {
                        while let Some(reply) = replies.recv().await {
                            if proxy.message(reply).is_err() {
                                break;
                            }
                        }
                    }
                }
            },
            State::receive,
        ),
    )
}
