use std::ops::Range;

use bevy_egui::egui::{self, Pos2, Rect, Vec2, pos2};

#[derive(Clone, Copy)]
pub(super) enum Cell {
    Corner,
    Header(usize),
    Label(usize),
    Value { row: usize, column: usize },
}

const HEADER: f32 = 52.;
const ROW: f32 = 29.;

pub(super) fn show(
    ui: &mut egui::Ui,
    height: f32,
    row_count: usize,
    column_count: usize,
    mut contents: impl FnMut(&mut egui::Ui, Cell),
) {
    let width = ui.available_width();
    let label_width = (width * 0.26).clamp(125., 215.);
    let column_width = ((width - label_width - 12.) / column_count.max(1) as f32).clamp(166., 340.);
    let content = Vec2::new(
        label_width + column_count as f32 * column_width,
        HEADER + row_count as f32 * ROW,
    );
    let height = height.min(content.y);
    let scroll = egui::ScrollArea::both()
        .auto_shrink(false)
        .max_height(height)
        .min_scrolled_height(height);
    scroll.show_viewport(ui, |ui, viewport| {
        ui.set_min_size(content);
        let origin = ui.max_rect().min;
        let viewport = viewport.translate(origin.to_vec2());
        let clip = viewport.intersect(ui.clip_rect());
        let pinned = pos2(viewport.left() + label_width, viewport.top() + HEADER);
        let rows = visible(
            pinned.y - origin.y - HEADER,
            clip.bottom() - origin.y - HEADER,
            ROW,
            row_count,
        );
        let columns = visible(
            pinned.x - origin.x - label_width,
            clip.right() - origin.x - label_width,
            column_width,
            column_count,
        );
        let headers = Rect::from_min_max(pos2(pinned.x, clip.top()), pos2(clip.right(), pinned.y))
            .intersect(clip);
        let fields = Rect::from_min_max(pos2(clip.left(), pinned.y), pos2(pinned.x, clip.bottom()))
            .intersect(clip);
        let body = Rect::from_min_max(pinned, clip.max).intersect(clip);
        for row in rows.clone() {
            let y = origin.y + HEADER + row as f32 * ROW;
            for column in columns.clone() {
                let x = origin.x + label_width + column as f32 * column_width;
                cell(
                    ui,
                    body,
                    pos2(x, y),
                    Vec2::new(column_width, ROW),
                    Cell::Value { row, column },
                    &mut contents,
                );
            }
            cell(
                ui,
                fields,
                pos2(viewport.left(), y),
                Vec2::new(label_width, ROW),
                Cell::Label(row),
                &mut contents,
            );
        }
        for column in columns {
            let x = origin.x + label_width + column as f32 * column_width;
            cell(
                ui,
                headers,
                pos2(x, viewport.top()),
                Vec2::new(column_width, HEADER),
                Cell::Header(column),
                &mut contents,
            );
        }
        cell(
            ui,
            clip,
            viewport.min,
            Vec2::new(label_width, HEADER),
            Cell::Corner,
            &mut contents,
        );
    });
}

fn visible(start: f32, end: f32, stride: f32, count: usize) -> Range<usize> {
    let start = ((start / stride).floor() as usize).min(count);
    let end = ((end / stride).ceil() as usize).min(count);
    start..end
}

fn cell(
    ui: &mut egui::Ui,
    clip: Rect,
    position: Pos2,
    size: Vec2,
    address: Cell,
    contents: &mut impl FnMut(&mut egui::Ui, Cell),
) {
    let rect = Rect::from_min_size(position, size);
    let clip = clip.intersect(rect);
    if !clip.is_positive() {
        return;
    }
    let visuals = ui.visuals();
    let header = visuals.widgets.noninteractive.bg_fill;
    let stripe = visuals.panel_fill.blend(visuals.faint_bg_color);
    let (id, fill) = match address {
        Cell::Corner => ((0, 0), header),
        Cell::Header(column) => ((0, column + 1), header),
        Cell::Label(row) => ((row + 1, 0), header),
        Cell::Value { row, column } => (
            (row + 1, column + 1),
            if row % 2 == 0 {
                visuals.panel_fill
            } else {
                stripe
            },
        ),
    };
    let painter = ui.painter().with_clip_rect(clip);
    painter.rect_filled(rect, 0., fill);
    painter.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        visuals.widgets.noninteractive.bg_stroke,
    );
    let padding = if matches!(address, Cell::Corner | Cell::Header(_)) {
        5.
    } else {
        3.
    };
    ui.scope_builder(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(rect.shrink2(egui::vec2(6., padding))),
        |ui| {
            ui.set_clip_rect(clip);
            ui.set_width((size.x - 12.).max(0.));
            contents(ui, address);
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_intersecting_rows_and_columns_take_layout() {
        assert_eq!(visible(120., 460., 170., 60), 0..3);
        assert_eq!(visible(9_330., 9_750., 170., 60), 54..58);
        assert_eq!(visible(9_500., 10_400., 170., 60), 55..60);
        assert_eq!(visible(0., 500., 170., 0), 0..0);
    }
}
