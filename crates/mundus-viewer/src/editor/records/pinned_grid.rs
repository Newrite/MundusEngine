use std::{collections::BTreeMap, ops::Range};

use bevy_egui::egui::{self, Pos2, Rect, Vec2, pos2};
use mundus_records::PackageId;

#[derive(Clone, Copy)]
pub(super) enum Cell {
    Corner,
    Header(usize),
    Label(usize),
    Value { row: usize, column: usize },
}

const HEADER: f32 = 72.;
const ROW: f32 = 29.;

#[derive(Default)]
pub(super) struct Grid {
    widths: BTreeMap<PackageId, f32>,
    field_width: Option<f32>,
    offset: Vec2,
    columns: Vec<PackageId>,
    available: f32,
    geometry: Option<Geometry>,
}

const MIN_FIELD: f32 = 95.;
const MIN_VERSION: f32 = 175.;

struct Geometry {
    field: f32,
    edges: Vec<f32>,
}

impl Geometry {
    fn new(
        available: f32,
        field: Option<f32>,
        widths: impl ExactSizeIterator<Item = Option<f32>> + Clone,
    ) -> Self {
        let max_field = (available - 105.).max(MIN_FIELD);
        let field = field
            .unwrap_or_else(|| (available * 0.21).clamp(125., 215.))
            .clamp(MIN_FIELD, max_field);
        let versions = widths.len();
        let (fixed, automatic) =
            widths
                .clone()
                .fold((0., 0), |(fixed, automatic), width| match width {
                    Some(width) => (fixed + width, automatic),
                    None => (fixed, automatic + 1),
                });
        let default = ((available - field - fixed) / automatic.max(1) as f32).max(MIN_VERSION);
        let mut edges = Vec::with_capacity(versions + 1);
        edges.push(0.);
        for width in widths {
            edges.push(edges.last().unwrap() + width.unwrap_or(default));
        }
        Self { field, edges }
    }

    fn columns(&self, start: f32, end: f32) -> Range<usize> {
        let first = self.edges[1..].partition_point(|right| *right <= start);
        let last = self.edges[..self.edges.len() - 1].partition_point(|left| *left < end);
        first..last.max(first)
    }

    fn column(&self, i: usize) -> (f32, f32) {
        (self.edges[i], self.edges[i + 1] - self.edges[i])
    }
}

impl Grid {
    pub(super) fn show<'a>(
        &mut self,
        ui: &mut egui::Ui,
        height: f32,
        row_count: usize,
        columns: impl ExactSizeIterator<Item = &'a PackageId> + Clone,
        mut contents: impl FnMut(&mut egui::Ui, Cell),
    ) {
        // Reserve the vertical scrollbar in the automatic widths so full-fit
        // layouts don't acquire a second scrollbar when their row count grows.
        let scrollbar = ui.spacing().scroll.allocated_width();
        let available = ui.available_width() - scrollbar;
        if !self.columns.iter().eq(columns.clone()) {
            self.columns = columns.cloned().collect();
            self.geometry = None;
            self.offset.x = 0.;
        }
        if self.available != available {
            self.available = available;
            self.geometry = None;
        }
        let geometry = self.geometry.get_or_insert_with(|| {
            Geometry::new(
                self.available,
                self.field_width,
                self.columns.iter().map(|id| self.widths.get(id).copied()),
            )
        });
        let content = Vec2::new(
            geometry.field + geometry.edges.last().unwrap(),
            HEADER + row_count as f32 * ROW,
        );
        let height = height.min(content.y + scrollbar).max(0.);
        self.offset.x = self.offset.x.min((content.x - available).max(0.));
        self.offset.y = self
            .offset
            .y
            .min((content.y - (height - scrollbar)).max(0.));
        let scroll = egui::ScrollArea::both()
            .id_salt("comparison grid")
            .auto_shrink(false)
            .scroll_offset(self.offset)
            .max_height(height)
            .min_scrolled_height(height);
        let mut resize = None;
        let output = scroll.show_viewport(ui, |ui, viewport| {
            ui.set_min_size(content);
            let origin = ui.max_rect().min;
            let viewport = viewport.translate(origin.to_vec2());
            let clip = viewport.intersect(ui.clip_rect());
            let pinned = pos2(viewport.left() + geometry.field, viewport.top() + HEADER);
            let rows = visible(
                pinned.y - origin.y - HEADER,
                clip.bottom() - origin.y - HEADER,
                ROW,
                row_count,
            );
            let columns = geometry.columns(
                pinned.x - origin.x - geometry.field,
                clip.right() - origin.x - geometry.field,
            );
            let headers =
                Rect::from_min_max(pos2(pinned.x, clip.top()), pos2(clip.right(), pinned.y))
                    .intersect(clip);
            let fields =
                Rect::from_min_max(pos2(clip.left(), pinned.y), pos2(pinned.x, clip.bottom()))
                    .intersect(clip);
            let body = Rect::from_min_max(pinned, clip.max).intersect(clip);
            for row in rows.clone() {
                let y = origin.y + HEADER + row as f32 * ROW;
                for column in columns.clone() {
                    let (x, width) = geometry.column(column);
                    cell(
                        ui,
                        body,
                        pos2(origin.x + geometry.field + x, y),
                        Vec2::new(width, ROW),
                        Cell::Value { row, column },
                        &mut contents,
                    );
                }
                cell(
                    ui,
                    fields,
                    pos2(viewport.left(), y),
                    Vec2::new(geometry.field, ROW),
                    Cell::Label(row),
                    &mut contents,
                );
            }
            for column in columns {
                let (x, width) = geometry.column(column);
                let x = origin.x + geometry.field + x;
                cell(
                    ui,
                    headers,
                    pos2(x, viewport.top()),
                    Vec2::new(width, HEADER),
                    Cell::Header(column),
                    &mut contents,
                );
                if let Some(width) = resize_handle(
                    ui,
                    headers,
                    x + width,
                    Some(&self.columns[column]),
                    width,
                    MIN_VERSION,
                    f32::INFINITY,
                ) {
                    resize = Some((Some(column), width));
                }
            }
            cell(
                ui,
                clip,
                viewport.min,
                Vec2::new(geometry.field, HEADER),
                Cell::Corner,
                &mut contents,
            );
            let corner = Rect::from_min_max(clip.min, pos2(pinned.x, pinned.y)).intersect(clip);
            if let Some(width) = resize_handle(
                ui,
                corner,
                pinned.x,
                None,
                geometry.field,
                MIN_FIELD,
                (available - 105.).max(MIN_FIELD),
            ) {
                resize = Some((None, width));
            }
        });
        self.offset = output.state.offset;
        if let Some((column, width)) = resize {
            if let Some(column) = column {
                let provider = &self.columns[column];
                if let Some(width) = width {
                    self.widths.insert(provider.clone(), width);
                } else {
                    self.widths.remove(provider);
                }
            } else {
                self.field_width = width;
            }
            self.geometry = None;
            ui.ctx().request_repaint();
        }
    }
}

fn resize_handle(
    ui: &mut egui::Ui,
    clip: Rect,
    edge: f32,
    provider: Option<&PackageId>,
    width: f32,
    min: f32,
    max: f32,
) -> Option<Option<f32>> {
    let area = Rect::from_min_max(pos2(edge - 7., clip.top()), pos2(edge + 1., clip.bottom()))
        .intersect(clip);
    if !area.is_positive() {
        return None;
    }
    let handle = ui.interact(
        area,
        ui.make_persistent_id(("column resize", provider)),
        egui::Sense::CLICK | egui::Sense::DRAG,
    );
    let line = if handle.hovered() || handle.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        ui.visuals().widgets.hovered.fg_stroke
    } else {
        ui.visuals().widgets.noninteractive.bg_stroke
    };
    ui.painter()
        .with_clip_rect(clip)
        .vline(edge - 1., area.y_range(), line);
    if handle.double_clicked() {
        Some(None)
    } else if handle.dragged() {
        Some(Some((width + handle.drag_delta().x).clamp(min, max)))
    } else {
        None
    }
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
    fn resized_columns_use_prefix_bounds_and_automatic_columns_fill_the_window() {
        let wide = Geometry::new(1280., Some(180.), [Some(260.), None].into_iter());
        assert_eq!(wide.column(0), (0., 260.));
        assert_eq!(wide.column(1), (260., 840.));
        let long = Geometry::new(790., None, (0..60).map(|i| (i == 52).then_some(400.)));
        assert_eq!(long.columns(9_200., 9_550.), 52..54);
        assert_eq!(long.columns(10_600., 11_200.), 59..60);
        assert_eq!(long.columns(175., 350.), 1..2);
    }

    #[test]
    fn only_intersecting_rows_and_columns_take_layout() {
        assert_eq!(visible(120., 460., 170., 60), 0..3);
        assert_eq!(visible(9_330., 9_750., 170., 60), 54..58);
        assert_eq!(visible(9_500., 10_400., 170., 60), 55..60);
        assert_eq!(visible(0., 500., 170., 0), 0..0);
    }
}
