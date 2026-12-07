use bevy_egui::egui::{self, Align2, PointerButton, Rect, pos2, vec2};

use super::{DockSide, Layout, Tab, layout};
use layout::Panel;

const SPLITTER_WIDTH: f32 = 9.;
const CONTENT_GAP: f32 = 8.;

pub(super) fn split(body: Rect, side: DockSide, width: f32) -> (Rect, Rect) {
    let edge = |x| pos2(x, body.bottom());
    match side {
        DockSide::Left => {
            let at = body.left() + width;
            (
                Rect::from_min_max(body.min, edge(at)),
                Rect::from_min_max(pos2(at, body.top()), body.max),
            )
        }
        DockSide::Right => {
            let at = body.right() - width;
            (
                Rect::from_min_max(pos2(at, body.top()), body.max),
                Rect::from_min_max(body.min, edge(at)),
            )
        }
    }
}

pub(super) fn panel(
    ui: &mut egui::Ui,
    layout: &mut Layout,
    tab: Tab,
    side: DockSide,
    body: Rect,
    bounds: Rect,
) -> Rect {
    if !bounds.is_positive() {
        return bounds;
    }
    let visuals = ui.visuals();
    ui.painter().rect_filled(bounds, 0., visuals.panel_fill);
    // Egui offers presses near a widget to its drag sense. Keep that entire
    // search radius, plus one physical pixel, inside the tool panel.
    let gutter = ui.style().interaction.interact_radius + ui.ctx().pixels_per_point().recip();
    let handle = splitter(bounds, side, gutter);
    if handle.is_positive() {
        let id = ui.id().with(("resize panel", tab));
        let resize = ui.interact(handle, id, egui::Sense::drag());
        let active = resize.dragged_by(PointerButton::Primary);
        let stopped = resize.drag_stopped_by(PointerButton::Primary);
        if active || stopped {
            resize_panel(ui.ctx(), &resize, tab, side, body, bounds, layout);
        }
        let stroke = if active {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            visuals.widgets.active.bg_stroke
        } else if resize.hovered() {
            visuals.widgets.hovered.bg_stroke
        } else {
            visuals.widgets.noninteractive.bg_stroke
        };
        ui.painter()
            .vline(handle.center().x, handle.y_range(), stroke);
        for offset in [-5., 0., 5.] {
            ui.painter().circle_filled(
                handle.center() + vec2(0., offset),
                1.,
                visuals.widgets.inactive.fg_stroke.color,
            );
        }
        resize
            .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
            .on_hover_text("Drag to resize");
    }
    let mut inset = bounds;
    match side {
        DockSide::Left => inset.max.x = handle.left(),
        DockSide::Right => inset.min.x = handle.right(),
    }
    let inset = inset.shrink(CONTENT_GAP.min(inset.width() * 0.25));
    let title = title(tab);
    let height = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
    let header = Rect::from_min_max(
        inset.min,
        pos2(inset.right(), (inset.top() + height).min(inset.bottom())),
    );
    dock_header(ui, layout, tab, title, body, header);
    Rect::from_min_max(pos2(inset.left(), header.bottom()), inset.max)
}

fn splitter(bounds: Rect, side: DockSide, gutter: f32) -> Rect {
    let gutter = gutter.min(bounds.width());
    let width = SPLITTER_WIDTH.min(bounds.width() - gutter);
    let mut handle = bounds;
    match side {
        DockSide::Left => {
            handle.max.x -= gutter;
            handle.min.x = handle.right() - width;
        }
        DockSide::Right => {
            handle.min.x += gutter;
            handle.max.x = handle.left() + width;
        }
    }
    handle
}

fn resize_panel(
    context: &egui::Context,
    response: &egui::Response,
    tab: Tab,
    side: DockSide,
    body: Rect,
    bounds: Rect,
    layout: &mut Layout,
) {
    let edge = match side {
        DockSide::Left => bounds.right(),
        DockSide::Right => bounds.left(),
    };
    let (pointer, origin) =
        context.input(|input| (input.pointer.interact_pos(), input.pointer.press_origin()));
    let Some(pointer) = pointer else {
        return;
    };
    let offset_id = response.id.with("grab offset");
    let started = response.drag_started_by(PointerButton::Primary);
    let offset = context.data_mut(|memory| {
        if started {
            memory.insert_temp(offset_id, origin.unwrap_or(pointer).x - edge);
        }
        memory.get_temp::<f32>(offset_id).unwrap_or_default()
    });
    let target = pointer.x - offset;
    let wanted = match side {
        DockSide::Left => target - body.left(),
        DockSide::Right => body.right() - target,
    };
    // Avoid replacing responsive defaults or a saved larger size on a grip click.
    if (wanted - bounds.width()).abs() >= 0.75 {
        let clamped = match tab {
            Tab::Records => layout::records_tree_width(body.width(), Some(wanted)),
            _ => layout::inspector_width(body.width(), Some(wanted)),
        };
        layout.edit_panel(tab, |panel| panel.width = Some(clamped));
    }
}

fn dock_header(
    ui: &mut egui::Ui,
    layout: &mut Layout,
    tab: Tab,
    title: &str,
    body: Rect,
    header: Rect,
) {
    let response = ui.interact(
        header,
        ui.id().with(("dock panel", tab)),
        egui::Sense::drag(),
    );
    let dragged = response.dragged_by(PointerButton::Primary);
    let stopped = response.drag_stopped_by(PointerButton::Primary);
    let style = ui.style().interact(&response);
    let painter = ui.painter().with_clip_rect(header);
    painter.rect_filled(header, style.corner_radius, style.weak_bg_fill);
    let grip = header.left_center() + vec2(9., 0.);
    for x in [-2., 2.] {
        for y in [-4., 0., 4.] {
            painter.circle_filled(grip + vec2(x, y), 1., style.text_color());
        }
    }
    painter.text(
        header.left_center() + vec2(20., 0.),
        Align2::LEFT_CENTER,
        title,
        egui::TextStyle::Button.resolve(ui.style()),
        style.text_color(),
    );
    if dragged {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    } else {
        response
            .on_hover_cursor(egui::CursorIcon::Grab)
            .on_hover_text("Drag this panel to a left or right dock target");
    }
    if !dragged && !stopped {
        return;
    }
    let pointer = ui.ctx().input(|input| input.pointer.interact_pos());
    for (side, label, align) in [
        (DockSide::Left, "Dock left", Align2::LEFT_CENTER),
        (DockSide::Right, "Dock right", Align2::RIGHT_CENTER),
    ] {
        let at = align.pos_in_rect(&body.shrink(12.));
        let target = align.anchor_size(at, vec2(112_f32.min(body.width() * 0.35), 42.));
        let hovered = pointer.is_some_and(|point| target.contains(point));
        if dragged {
            draw_drop_target(ui, target, label, hovered);
        } else if hovered {
            layout.edit_panel(tab, |panel| panel.side = side);
        }
    }
}

fn draw_drop_target(ui: &egui::Ui, target: Rect, label: &str, hovered: bool) {
    let visuals = ui.visuals();
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new("dock targets"),
    ));
    let selection = visuals.selection;
    let fill = if hovered {
        selection.bg_fill
    } else {
        visuals.window_fill()
    };
    painter.rect(
        target,
        visuals.window_corner_radius,
        fill,
        selection.stroke,
        egui::StrokeKind::Inside,
    );
    painter.text(
        target.center(),
        Align2::CENTER_CENTER,
        label,
        egui::TextStyle::Button.resolve(ui.style()),
        if hovered {
            selection.stroke.color
        } else {
            visuals.text_color()
        },
    );
}

fn title(tab: Tab) -> &'static str {
    match tab {
        Tab::World => "World inspector",
        Tab::Terrain => "Terrain tools",
        Tab::Records => "Records tree",
        Tab::Changes => unreachable!("Changes is a workspace"),
    }
}

pub(in crate::editor) fn records_columns(
    ui: &mut egui::Ui,
    layout: &mut Layout,
) -> (Option<Rect>, Rect) {
    let body = ui.max_rect();
    let Some(Panel {
        side,
        width,
        visible: true,
    }) = layout.panel(Tab::Records)
    else {
        return (None, body.shrink(CONTENT_GAP));
    };
    let width = layout::records_tree_width(body.width(), width);
    let (tree, detail) = split(body, side, width);
    let content = panel(ui, layout, Tab::Records, side, body, tree);
    (
        content.is_positive().then_some(content),
        detail.shrink(CONTENT_GAP),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_pointer_resizes_and_docks_the_same_panel() {
        let context = egui::Context::default();
        let body = Rect::from_min_size(egui::Pos2::ZERO, vec2(800., 600.));
        let tab = Tab::World;
        let mut layout = Layout::default();
        let modifiers = egui::Modifiers::NONE;
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers,
        };
        let mut frame = |events| {
            let input = egui::RawInput {
                screen_rect: Some(body),
                events,
                ..Default::default()
            };
            let _ = context.run_ui(input, |ui| {
                let current = layout.panel(tab).unwrap();
                let width = layout::inspector_width(body.width(), current.width);
                let (bounds, _) = split(body, current.side, width);
                panel(ui, &mut layout, tab, current.side, body, bounds);
            });
            (layout.panel(tab).unwrap(), context.egui_is_using_pointer())
        };
        let scene_edge = pos2(519., 300.);
        let panel_edge = pos2(520., 300.);
        assert_eq!(frame(vec![]).0.width, None);
        for edge in [scene_edge, panel_edge] {
            frame(vec![egui::Event::PointerMoved(edge)]);
            assert!(!frame(vec![button(edge, true)]).1);
            assert_eq!(frame(vec![button(edge, false)]).0.width, None);
        }

        let grip = pos2(530., 300.);
        let resized = pos2(489., 300.);
        frame(vec![egui::Event::PointerMoved(grip)]);
        assert!(frame(vec![button(grip, true)]).1);
        assert_eq!(
            frame(vec![egui::Event::PointerMoved(resized)]).0.width,
            Some(321.)
        );
        frame(vec![button(resized, false)]);

        let header = pos2(538., 17.);
        let drop = pos2(64., 300.);
        frame(vec![egui::Event::PointerMoved(header)]);
        frame(vec![button(header, true)]);
        assert_eq!(
            frame(vec![egui::Event::PointerMoved(drop)]).0.side,
            DockSide::Right
        );
        let docked = frame(vec![button(drop, false)]).0;
        assert_eq!(docked.side, DockSide::Left);
        assert_eq!(docked.width, Some(321.));
    }

    #[test]
    fn splitter_grab_area_stays_on_panel_side_of_the_camera_edge() {
        let body = Rect::from_min_max(pos2(0., 70.4), pos2(1024.8, 672.8));
        for side in [DockSide::Left, DockSide::Right] {
            let (panel, view) = split(body, side, 324.8);
            let radius = 5.;
            let handle = splitter(panel, side, radius + 1. / 1.25);
            assert!(!handle.expand(radius).intersects(view));
            assert!(handle.contains(handle.center()));
        }
    }
}
