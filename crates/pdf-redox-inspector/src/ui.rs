use crate::{
    camera::Camera,
    config_editor::{Field, Preset},
    state::{State, Tab, object_name},
    worker::Side,
};
use pdf_redox::inspection::PaintKind;
use serde_json::Value;
use std::path::PathBuf;
use yarugc_app::{
    AnyWidgetView, Color, WidgetView,
    core::fork,
    kurbo::{Affine, Axis, Rect, Size, Stroke},
    peniko::Fill,
    style::Style as _,
    view::{
        FlexExt, canvas, checkbox, flex_col, flex_row, label, portal, prose, split, task,
        text_button, text_input, virtual_scroll,
    },
    yarugc_widgets::{
        imaging::{ClipRef, Painter, record::Scene},
        layout::{AsUnit, Dim},
    },
};

type View = Box<AnyWidgetView<State>>;

fn tint(kind: PaintKind) -> Color {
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
    };
    Color::from_rgb8(rgb.0, rgb.1, rgb.2)
}

fn fill_rule(rule: pdf_redox::inspection::PaintFillRule) -> Fill {
    match rule {
        pdf_redox::inspection::PaintFillRule::NonZero => Fill::NonZero,
        pdf_redox::inspection::PaintFillRule::EvenOdd => Fill::EvenOdd,
    }
}

fn draw(state: &mut State, scene: &mut Scene, size: Size) {
    if state.canvas_size != size {
        state.canvas_size = size;
        state.schedule();
    }
    let mut painter = Painter::new(scene);
    painter
        .fill(
            Rect::from_origin_size((0.0, 0.0), size),
            Color::from_rgb8(31, 35, 43),
        )
        .draw();
    for side in [Side::Before, Side::After] {
        if !state.split && side != state.active {
            continue;
        }
        let Some(pane) = state.pane(side) else {
            continue;
        };
        painter.with_fill_clip(pane.rect, |painter| {
            let Some(page) = &state.pages[side.index()] else {
                return;
            };
            let rect = pane.transform.transform_rect_bbox(page.inspection.extent);
            painter.with_fill_clip(rect, |painter| {
                painter.fill(rect, Color::WHITE).draw();
                if !state.geometry_only {
                    let image = &page.image.image;
                    let extent = page.inspection.extent;
                    let transform = pane.transform
                        * Affine::scale_non_uniform(
                            extent.width() / f64::from(image.width),
                            extent.height() / f64::from(image.height),
                        );
                    painter.draw_image(&page.image, transform);
                }
                for (id, node) in page.inspection.nodes.iter().enumerate() {
                    let selected = side == state.active
                        && (state.tab == Tab::Paint && state.selection == Some(id)
                            || state.tab == Tab::Objects
                                && state.object.is_some()
                                && state.object == node.source);
                    if node.kind == PaintKind::InvisibleText && !state.invisible && !selected {
                        continue;
                    }
                    if (state.colors || state.geometry_only || selected)
                        && (!node.kind.is_scope() || selected)
                    {
                        let color = if selected {
                            Color::from_rgb8(255, 60, 130)
                        } else {
                            tint(node.kind)
                        };
                        let mut clips = 0;
                        for &clip in node.clip_indices() {
                            for shape in &page.inspection.nodes[clip].shapes {
                                painter.push_clip(
                                    ClipRef::fill_with_rule(&shape.path, fill_rule(shape.rule))
                                        .with_transform(pane.transform),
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
                                .transform(pane.transform)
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
                                pane.transform.transform_rect_bbox(bounds),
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
            });
        });
    }
    if state.split {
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
    flex_col((
        flex_row((
            text_input(s.path.clone(), |s: &mut State, v| s.path = v).flex(1.0),
            text_button("Open before", |s: &mut State| {
                s.open(Side::Before, PathBuf::from(&s.path))
            })
            .disabled(s.busy),
            text_button("Open after", |s: &mut State| {
                s.open(Side::After, PathBuf::from(&s.path))
            })
            .disabled(s.busy),
            text_button("Optimize", State::optimize).disabled(s.busy || s.docs[0].is_none()),
            text_button("Save after", State::save).disabled(s.busy || s.docs[1].is_none()),
        )),
        flex_row((
            text_button("Previous", |s: &mut State| s.go(s.page.saturating_sub(1)))
                .disabled(s.page == 0),
            label(format!(
                "Page {} / {}",
                if s.count() == 0 { 0 } else { s.page + 1 },
                s.count()
            )),
            text_button("Next", |s: &mut State| s.go(s.page + 1)).disabled(s.page + 1 >= s.count()),
            text_button("−", |s: &mut State| s.zoom(0.8)),
            label(format!("{:.0}% fit", s.camera.zoom * 100.0)),
            text_button("+", |s: &mut State| s.zoom(1.25)),
            text_button("Fit", |s: &mut State| {
                s.camera = Camera::default();
                s.schedule();
            }),
            checkbox("Side by side", s.split, |s: &mut State, v| {
                s.split = v;
                s.schedule();
            }),
            text_button("Before", |s: &mut State| s.set_side(Side::Before))
                .disabled(s.active == Side::Before),
            text_button("After", |s: &mut State| s.set_side(Side::After))
                .disabled(s.active == Side::After),
        )),
        flex_row((
            checkbox("Object colors", s.colors, |s: &mut State, v| s.colors = v),
            checkbox("Geometry only", s.geometry_only, |s: &mut State, v| {
                s.geometry_only = v
            }),
            checkbox("Bounds", s.bounds, |s: &mut State, v| s.bounds = v),
            checkbox("Invisible text", s.invisible, |s: &mut State, v| {
                s.invisible = v
            }),
            label("Drag to pan · Wheel to zoom · Click to inspect / cycle"),
        )),
    ))
    .gap(4.px())
}

fn field_view(field: Field) -> View {
    let Field { path, value, draft } = field;
    if let Some(v) = value.as_bool() {
        return checkbox(path.clone(), v, move |s: &mut State, b| {
            s.config.set(&path, Value::Bool(b))
        })
        .boxed();
    }
    let choices: &[&str] = match path.as_str() {
        "/image_policy/mode" => &["preserve", "perceptual", "print"],
        "/optimization_goal" => &["size", "processing"],
        "/privacy/level" => &["none", "metadata", "best-effort"],
        "/preservation/annotations" => &["preserve", "appearance-only", "discard"],
        _ => &[],
    };
    if !choices.is_empty() {
        let buttons = choices
            .iter()
            .map(|&choice| {
                let p = path.clone();
                text_button(choice, move |s: &mut State| {
                    if p == "/image_policy/mode" {
                        if let Err(e) = s.config.image_mode(choice) {
                            s.status = e.to_string();
                        }
                    } else {
                        s.config.set(&p, Value::String(choice.to_owned()));
                    }
                })
                .disabled(value.as_str() == Some(choice))
                .boxed()
            })
            .collect::<Vec<_>>();
        return flex_col((prose(path), flex_col(buttons))).boxed();
    }
    flex_col((
        prose(path.clone()),
        text_input(draft, move |s: &mut State, v| {
            s.config.edit(path.clone(), v)
        }),
    ))
    .boxed()
}

fn config_panel(s: &State) -> impl WidgetView<State> + use<> {
    let presets = [
        ("Size", Preset::Size),
        ("Processing", Preset::Processing),
        ("Perceptual", Preset::Perceptual),
        ("Print", Preset::Print),
    ]
    .into_iter()
    .map(|(name, preset)| {
        text_button(name, move |s: &mut State| {
            if let Err(e) = s.config.preset(preset) {
                s.status = e.to_string();
            }
        })
        .boxed()
    })
    .collect::<Vec<_>>();
    let fields = s
        .config
        .fields()
        .into_iter()
        .map(field_view)
        .collect::<Vec<_>>();
    flex_col((
        label("OPTIMIZER CONFIGURATION"),
        flex_row(presets),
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
        move |s: &mut State| s.select_object(id),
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

fn detail(s: &State) -> View {
    if s.tab == Tab::Objects {
        if let Some(d) = &s.details {
            return flex_col((
                prose(format!(
                    "{} · {}{}",
                    object_name(d.id),
                    d.label,
                    d.encoded_bytes
                        .map_or_else(String::new, |n| format!(" · {n} encoded bytes"))
                )),
                virtual_scroll(d.entries.len(), detail_row)
                    .extent_revision(s.revision)
                    .flex(1.0),
            ))
            .boxed();
        }
        return label("Select a COS object").boxed();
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
    flex_col(items).boxed()
}

fn inspect_panel(s: &State) -> impl WidgetView<State> + use<> {
    let list: View = match s.tab {
        Tab::Paint => virtual_scroll(s.rows.len(), paint_row)
            .jump_to(s.jump)
            .extent_revision(s.revision)
            .boxed(),
        Tab::Objects => virtual_scroll(s.object_rows.len(), object_row)
            .jump_to(s.jump)
            .extent_revision(s.revision)
            .boxed(),
        Tab::Report => virtual_scroll(s.report.len(), |s: &mut State, i| {
            prose(s.report.get(i).cloned().unwrap_or_default())
        })
        .extent_revision(s.revision)
        .boxed(),
    };
    let catalog = s.docs[s.active.index()].as_ref().map(|d| d.catalog);
    let page = s.pages[s.active.index()]
        .as_ref()
        .and_then(|p| p.inspection.page_object);
    let pane: View = if s.tab == Tab::Report {
        list
    } else {
        split(list, detail(s))
            .split_axis(Axis::Vertical)
            .split_point(0.6)
            .boxed()
    };
    flex_col((
        label(format!("INSPECT · {:?}", s.active)),
        flex_row((
            text_button("Paint", |s: &mut State| s.set_tab(Tab::Paint))
                .disabled(s.tab == Tab::Paint),
            text_button("COS", |s: &mut State| s.set_tab(Tab::Objects))
                .disabled(s.tab == Tab::Objects),
            text_button("Report", |s: &mut State| s.set_tab(Tab::Report))
                .disabled(s.tab == Tab::Report),
        )),
        text_input(s.query.clone(), State::filter),
        flex_row((
            text_button("Catalog", move |s: &mut State| {
                if let Some(id) = catalog {
                    s.select_object(id);
                }
            })
            .disabled(catalog.is_none()),
            text_button("Page dictionary", move |s: &mut State| {
                if let Some(id) = page {
                    s.select_object(id);
                }
            })
            .disabled(page.is_none()),
        )),
        pane.flex(1.0),
    ))
    .padding(6.px())
}

fn canvas_panel(s: &State) -> impl WidgetView<State> + use<> {
    let heading = if s.split {
        "BEFORE  |  AFTER".to_owned()
    } else {
        format!("{:?} · aligned comparison", s.active)
    };
    let legend = [
        PaintKind::Vector,
        PaintKind::Text,
        PaintKind::Image,
        PaintKind::Stencil,
        PaintKind::Pattern,
        PaintKind::InvisibleText,
    ]
    .into_iter()
    .map(|kind| prose(format!("{kind:?}")).text_color(tint(kind)).boxed())
    .collect::<Vec<_>>();
    flex_col((
        label(heading),
        canvas(|s: &mut State, _ctx, scene, size| draw(s, scene, size))
            .on_input(State::input)
            .flex(1.0),
        flex_row(legend),
    ))
    .padding(4.px())
}

pub fn view(s: &mut State) -> impl WidgetView<State> + use<> {
    let summary = [Side::Before, Side::After]
        .into_iter()
        .map(|side| {
            s.docs[side.index()].as_ref().map_or_else(
                || format!("{side:?}: —"),
                |d| {
                    format!(
                        "{side:?}: {} bytes · {} pages · {} objects",
                        d.bytes,
                        d.pages,
                        d.objects.len()
                    )
                },
            )
        })
        .collect::<Vec<_>>()
        .join("  |  ");
    let view = flex_col((
        toolbar(s),
        split(
            config_panel(s),
            split(canvas_panel(s), inspect_panel(s)).split_point_from_end(360.px()),
        )
        .split_point_from_start(300.px())
        .flex(1.0),
        prose(summary),
        prose(s.status.clone()),
    ))
    .gap(5.px())
    .padding(6.px());
    fork(
        view,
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
