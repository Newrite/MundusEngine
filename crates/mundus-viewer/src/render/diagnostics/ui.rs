use bevy_egui::egui;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Scene,
    Channel(Mode),
    Tiles,
    SurfaceTiles,
    LightingTiles,
    GeometryTiles,
    WorldTiles,
}

impl View {
    fn modes(&self) -> &[Mode] {
        match self {
            Self::Scene => &[],
            Self::Channel(mode) => std::slice::from_ref(mode),
            Self::Tiles => &Mode::DEFAULT,
            Self::SurfaceTiles => &Mode::SURFACE,
            Self::LightingTiles => &Mode::LIGHTING,
            Self::GeometryTiles => &Mode::GEOMETRY,
            Self::WorldTiles => &Mode::WORLD,
        }
    }
}

pub(crate) struct ViewMenu {
    view: View,
    depth_range: DepthRange,
    images: Vec<(Mode, egui::TextureHandle)>,
    displayed: Option<(u64, DepthRange)>,
    next_refresh: Instant,
    last_pixel: Option<UVec2>,
    shadow_cascade: Option<u32>,
}

impl Default for ViewMenu {
    fn default() -> Self {
        Self {
            view: View::Scene,
            depth_range: DepthRange::default(),
            images: Vec::new(),
            displayed: None,
            next_refresh: Instant::now(),
            last_pixel: None,
            shadow_cascade: None,
        }
    }
}

impl ViewMenu {
    pub(crate) fn menu(
        &mut self,
        ui: &mut egui::Ui,
        diagnostics: &mut Diagnostics,
        mut note: impl FnMut(&'static str, &egui::Response, egui::Rect),
    ) {
        let response = ui.menu_button("View", |ui| {
            let previous = self.view;
            ui.selectable_value(&mut self.view, View::Scene, "Live scene");
            for mode in Mode::ALL {
                ui.selectable_value(&mut self.view, View::Channel(mode), mode.label())
                    .on_hover_text(mode.source());
            }
            let tiles = ui.selectable_value(&mut self.view, View::Tiles, "Compare frame tiles");
            note("tiles", &tiles, ui.clip_rect());
            ui.selectable_value(&mut self.view, View::SurfaceTiles, "Compare surface tiles");
            ui.selectable_value(
                &mut self.view,
                View::LightingTiles,
                "Compare lighting tiles",
            );
            ui.selectable_value(
                &mut self.view,
                View::GeometryTiles,
                "Compare geometry tiles",
            );
            let world = ui.selectable_value(&mut self.view, View::WorldTiles, "Compare open-world tiles");
            note("world-tiles", &world, ui.clip_rect());
            if self.view != previous {
                self.reset(diagnostics);
                ui.close();
            }
            if self.view.modes().contains(&Mode::Depth) {
                ui.separator();
                ui.menu_button(
                    format!("Depth range · {}", self.depth_range.label()),
                    |ui| {
                        for range in DepthRange::PRESETS {
                            ui.selectable_value(&mut self.depth_range, range, range.label());
                        }
                    },
                );
            }
            if self.view.modes().is_empty() {
                return;
            }
            let save = ui.add_enabled(
                diagnostics.job.is_none(),
                egui::Button::new("Save frame capture"),
            );
            note("save", &save, ui.clip_rect());
            if save.clicked()
                && let Some(path) = diagnostics.editor_output.clone()
            {
                diagnostics.start_capture(
                    path,
                    self.view.modes().to_vec(),
                    self.depth_range,
                    self.last_pixel.into_iter().collect(),
                    false,
                );
                ui.close();
            }
        });
        note("menu", &response.response, ui.clip_rect());
    }

    fn reset(&mut self, diagnostics: &mut Diagnostics) {
        if diagnostics.job.is_none() {
            diagnostics.request = None;
            diagnostics.latest = None;
        }
        self.displayed = None;
        self.images.clear();
        self.last_pixel = None;
        self.shadow_cascade = None;
        self.next_refresh = Instant::now();
    }

    pub(crate) fn draw(
        &mut self,
        context: &egui::Context,
        viewport: Option<egui::Rect>,
        diagnostics: &mut Diagnostics,
        stream: &Stream,
    ) {
        let Some(viewport) = viewport.filter(|_| self.view != View::Scene) else {
            if !self.images.is_empty() {
                self.reset(diagnostics);
            }
            return;
        };
        let modes = self.view.modes();
        let size = UVec2::new(
            (viewport.width() * context.pixels_per_point()).round() as u32,
            (viewport.height() * context.pixels_per_point()).round() as u32,
        );
        let now = Instant::now();
        if diagnostics.request.is_none() && diagnostics.job.is_none() && now >= self.next_refresh {
            diagnostics.submit(modes.to_vec());
            self.next_refresh = now + Duration::from_millis(220);
        }
        let frame = diagnostics.latest.as_ref().filter(|frame| {
            frame.size() == size && modes.iter().all(|&mode| frame.plane(mode).is_some())
        });
        if let View::Channel(mode) = self.view
            && mode.world()
            && let Some(frame) = frame
        {
            self.draw_world_table(context, viewport, frame, mode);
            return;
        }
        let painter = context
            .layer_painter(egui::LayerId::background())
            .with_clip_rect(viewport);
        for (index, &mode) in modes.iter().enumerate() {
            let tile = tile_rect(viewport, modes.len(), index);
            painter.rect_filled(tile, 0., egui::Color32::from_rgb(25, 34, 42));
            let mut title = mode.label().to_owned();
            if mode == Mode::Depth {
                title.push_str(&format!(" · {}", self.depth_range.label()));
            }
            if let Some(frame) = frame {
                if self.displayed != Some((frame.request, self.depth_range)) {
                    self.images.clear();
                    self.images.extend(modes.iter().filter(|mode| !mode.world()).filter_map(|&mode| {
                        let plane = frame.plane(mode)?;
                        let rgba = capture::visualize(frame, plane, self.depth_range);
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [size.x as usize, size.y as usize],
                            rgba.as_raw(),
                        );
                        Some((
                            mode,
                            context.load_texture(mode.code(), image, egui::TextureOptions::NEAREST),
                        ))
                    }));
                    self.displayed = Some((frame.request, self.depth_range));
                }
                if let Some((_, texture)) = self.images.iter().find(|(channel, _)| *channel == mode)
                {
                    painter.image(
                        texture.id(),
                        tile,
                        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                        egui::Color32::WHITE,
                    );
                }
                if let Some(plane) = frame.plane(mode) {
                    let mut lines = vec![format!("{title} · frame {}", frame.frame)];
                    if plane.availability.status != Status::Ready {
                        lines.push(status_text(plane.availability));
                    }
                    if mode.world() && let Some(report) = &frame.world {
                        let visible_lines = (tile.height() / 16.).floor() as usize;
                        lines.extend(report.lines(mode).iter().filter(|line| !line.starts_with("  "))
                            .take(visible_lines.saturating_sub(lines.len())).cloned());
                    }
                    if let Some(key) = plane
                        .geometry
                        .as_ref()
                        .and_then(|receipt| receipt.placement_key())
                    {
                        lines.push(format!("Placement {key}"));
                    }
                    if let Some(generation) = plane.gi.and_then(|gi| gi.runtime_generation) {
                        lines.push(format!("Bound runtime GI generation {generation}"));
                    }
                    if !mode.world() && let Some(pixel) = context.pointer_hover_pos().and_then(|pointer| {
                        if context.any_popup_open()
                            || context
                                .layer_id_at(pointer)
                                .is_some_and(|layer| layer.order != egui::Order::Background)
                        {
                            return None;
                        }
                        sample_pixel(tile, size, pointer)
                    }) {
                        let pixel = geometry::marker_source(frame, plane, pixel);
                        self.last_pixel = Some(pixel);
                        let sample = frame.sample(plane, pixel);
                        let source = pixel + UVec2::from_array(frame.camera.viewport_origin);
                        lines.push(format!(
                            "Target {}, {} · {}",
                            source.x,
                            source.y,
                            describe(mode, sample)
                        ));
                        if !mode.geometry().is_some_and(|mode| mode.selected())
                            && let Some(key) = frame.placement_key(stream, pixel)
                        {
                            lines.push(key);
                        }
                    }
                    annotate(&painter.with_clip_rect(tile), tile, &lines);
                }
            } else {
                annotate(&painter, tile, &[format!("{title} · Pending")]);
            }
        }
    }
    fn draw_world_table(
        &mut self,
        context: &egui::Context,
        viewport: egui::Rect,
        frame: &Frame,
        mode: Mode,
    ) {
        let Some((report, plane)) = frame.world.as_ref().zip(frame.plane(mode)) else { return };
        let details = report.lines(mode);
        let cascades = if mode == Mode::ShadowLod { report.cascades() } else { Default::default() };
        if self.shadow_cascade.is_some_and(|cascade| !cascades.contains(&cascade)) {
            self.shadow_cascade = None;
        }
        egui::Area::new(egui::Id::new("open-world diagnostic frame"))
            .fixed_pos(viewport.min)
            .order(egui::Order::Middle)
            .show(context, |ui| {
                ui.set_clip_rect(viewport);
                egui::Frame::new().fill(egui::Color32::from_rgb(25, 34, 42))
                    .inner_margin(12)
                    .show(ui, |ui| {
                        ui.set_width((viewport.width() - 24.).max(0.));
                        ui.set_min_height((viewport.height() - 24.).max(0.));
                        ui.horizontal_wrapped(|ui| {
                            ui.heading(mode.label());
                            ui.label(format!("{} · frame {}", frame.camera.name, frame.frame));
                        });
                        if plane.availability.status != Status::Ready {
                            ui.label(status_text(plane.availability));
                        }
                        if !cascades.is_empty() {
                            egui::ComboBox::from_id_salt("physical directional cascade")
                                .selected_text(self.shadow_cascade.map_or_else(|| "All cascades".into(), |cascade| format!("Cascade {cascade}")))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.shadow_cascade, None, "All cascades");
                                    for cascade in cascades {
                                        ui.selectable_value(&mut self.shadow_cascade, Some(cascade), format!("Cascade {cascade}"));
                                    }
                                });
                        }
                        for line in details.iter().filter(|line| !line.starts_with("  ")).take(8) {
                            ui.label(line);
                        }
                        ui.separator();
                        let count = report.detail_count(mode, self.shadow_cascade);
                        let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
                        egui::ScrollArea::vertical()
                            .id_salt((mode.code(), self.shadow_cascade))
                            .show_rows(ui, row_height, count, |ui, rows| {
                                for i in rows {
                                    if let Some(row) = report.detail_row(mode, self.shadow_cascade, i) {
                                        ui.add(egui::Label::new(egui::RichText::new(&row).monospace()).truncate())
                                            .on_hover_text(row);
                                    }
                                }
                            });
                    });
            });
    }
}

fn tile_rect(viewport: egui::Rect, count: usize, index: usize) -> egui::Rect {
    if count == 1 {
        return viewport;
    }
    let size = viewport.size() * 0.5;
    let position =
        viewport.min + egui::vec2(size.x * (index % 2) as f32, size.y * (index / 2) as f32);
    egui::Rect::from_min_size(position, size)
}

fn sample_pixel(tile: egui::Rect, size: UVec2, pointer: egui::Pos2) -> Option<UVec2> {
    if pointer.x < tile.min.x
        || pointer.y < tile.min.y
        || pointer.x >= tile.max.x
        || pointer.y >= tile.max.y
    {
        return None;
    }
    let local = pointer - tile.min;
    let pixel = Vec2::new(local.x / tile.width(), local.y / tile.height()) * size.as_vec2();
    Some(pixel.floor().as_uvec2().min(size - UVec2::ONE))
}

fn status_text(availability: Availability) -> String {
    availability.reason.map_or_else(
        || availability.status.label().to_owned(),
        |reason| format!("{} · {reason}", availability.status.label()),
    )
}

fn describe(mode: Mode, sample: Sample) -> String {
    let value = match sample.value {
        Some(Value::Color([r, g, b, a])) => format!("sRGB {r}, {g}, {b}, {a}"),
        Some(Value::Scalar(value)) if mode == Mode::Depth => format!("{value:.4} m"),
        Some(Value::Scalar(value)) if mode == Mode::TriangleDensity => {
            format!("{value:e} {}", mode.units())
        }
        Some(Value::Scalar(value)) => format!("{value:.5} {}", mode.units()),
        Some(Value::Count(value)) => format!("{value} {}", mode.units()),
        Some(Value::VertexColor([r, g, b, a])) => {
            format!("[{r:.5}, {g:.5}, {b:.5}, {a:.5}] {}", mode.units())
        }
        Some(Value::Id(value)) => format!("ID {value}"),
        Some(Value::Vector([x, y, z])) => format!("[{x:.5}, {y:.5}, {z:.5}] {}", mode.units()),
        Some(Value::Shadow(shadow)) => {
            let light = shadow.directional_light_index;
            let source = match shadow.source {
                deferred::ShadowSource::Cascade => {
                    let index = shadow.cascade_index.unwrap_or_default();
                    let mix = shadow.next_cascade_weight.unwrap_or_default();
                    if mix > 0. {
                        format!("C{index}, {:.1}% C{}", mix * 100., index + 1)
                    } else {
                        format!("C{index}")
                    }
                }
                deferred::ShadowSource::CertifiedRaySegment => "certified ray segment".to_owned(),
                deferred::ShadowSource::BeyondCascades => "beyond cascade range".to_owned(),
            };
            format!(
                "{:.5} visibility · Light {light} · {source}",
                shadow.visibility
            )
        }
        None => return status_text(sample.availability),
    };
    if sample.availability.status == Status::Ready {
        sample
            .availability
            .reason
            .map_or_else(|| value.clone(), |reason| format!("{value} · {reason}"))
    } else {
        format!("{} · {value}", sample.availability.status.label())
    }
}

fn annotate(painter: &egui::Painter, tile: egui::Rect, lines: &[String]) {
    let font = egui::FontId::proportional(13.);
    let galley = painter.layout(
        lines.join("\n"),
        font,
        egui::Color32::WHITE,
        tile.width().max(20.) - 20.,
    );
    let pos = tile.min + egui::vec2(8., 7.);
    let background = egui::Rect::from_min_size(pos, galley.size() + egui::vec2(14., 10.));
    painter.rect_filled(background, 3., egui::Color32::from_black_alpha(220));
    painter.galley(pos + egui::vec2(7., 5.), galley, egui::Color32::WHITE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triangle_density_preserves_small_values_and_marks_uncovered_samples() {
        let mode = Mode::TriangleDensity;
        let tiny = describe(mode, Sample::new(Value::Scalar(3.5e-6)));
        assert_eq!(tiny, "3.5e-6 px⁻² (main pass)");
        assert_eq!(
            describe(mode, Sample::new(Value::Scalar(0.))),
            "0e0 px⁻² (main pass)",
        );
        let measured = 1.4035788e-5_f32;
        let label = describe(mode, Sample::new(Value::Scalar(measured)));
        assert_eq!(
            label
                .strip_suffix(" px⁻² (main pass)")
                .unwrap()
                .parse::<f32>()
                .unwrap(),
            measured,
        );
        assert_eq!(
            describe(
                mode,
                Sample::empty(Availability::new(Status::Uncovered, Some("no sample")))
            ),
            "Uncovered · no sample",
        );
    }

    #[test]
    fn cursor_uses_one_channel_tile_and_excludes_its_right_bottom_edge() {
        let viewport = egui::Rect::from_min_size(egui::pos2(15., 70.), egui::vec2(800., 600.));
        let tile = tile_rect(viewport, 4, 3);
        assert_eq!(
            sample_pixel(tile, UVec2::new(1000, 750), tile.center()),
            Some(UVec2::new(500, 375))
        );
        assert_eq!(sample_pixel(tile, UVec2::new(1000, 750), tile.max), None);
        assert_eq!(
            sample_pixel(tile, UVec2::new(1000, 750), viewport.min),
            None
        );
    }
}
