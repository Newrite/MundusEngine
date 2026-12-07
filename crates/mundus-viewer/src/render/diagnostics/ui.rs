use std::sync::Arc;

use bevy_egui::{EguiContexts, egui};
use mundus_records::PlacementKey;

use super::*;

const REFRESH: Duration = Duration::from_millis(100);
const TABLE_REFRESH: Duration = Duration::from_millis(220);
const WORLD_AVAILABILITY_REFRESH: Duration = Duration::from_secs(1);
const POINT_REFRESH: Duration = Duration::from_millis(350);
const TIMEOUT: Duration = Duration::from_secs(2);
const ATTEMPTS: u8 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Scene,
    Channel(Mode),
    Compare(&'static str, &'static [Mode]),
}

impl View {
    fn modes(&self) -> &[Mode] {
        match self {
            Self::Scene => &[],
            Self::Channel(mode) => std::slice::from_ref(mode),
            Self::Compare(_, modes) => modes,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Scene => "Live scene",
            Self::Channel(mode) => mode.label(),
            Self::Compare(label, _) => label,
        }
    }
}

struct Presented {
    frame: Arc<Frame>,
    slot: Option<usize>,
}

struct Tile {
    mode: Mode,
    textures: Option<[preview::Texture; 2]>,
    current: Option<Presented>,
    state: Availability,
    recheck_at: Option<Instant>,
    attempts: u8,
    painted: Option<u64>,
}

impl Tile {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            textures: None,
            current: None,
            state: Availability::pending("waiting for the next render frame"),
            recheck_at: None,
            attempts: 0,
            painted: None,
        }
    }

    fn can_refresh(&self, now: Instant) -> bool {
        self.attempts < ATTEMPTS
            && match self.state.status {
                Status::Unsupported => false,
                Status::Disabled => self.recheck_at.is_some_and(|time| now >= time),
                _ => true,
            }
    }

    fn observe(&mut self, state: Availability, now: Instant) {
        self.state = state;
        self.attempts = 0;
        // A linked mirror or directional layer can enter this camera's view
        // without changing rooms or replacing its viewport.
        self.recheck_at = (state.status == Status::Disabled
            && matches!(self.mode, Mode::ReflectionLod | Mode::ShadowLod))
        .then_some(now + WORLD_AVAILABILITY_REFRESH);
    }

    fn retry(&mut self, state: Availability) {
        self.attempts += 1;
        self.state = if self.attempts >= ATTEMPTS {
            Availability::new(Status::Failed, state.reason)
        } else {
            state
        };
    }

    fn next_slot(&self) -> usize {
        self.current
            .as_ref()
            .and_then(|current| current.slot)
            .map_or(0, |slot| 1 - slot)
    }
}

#[derive(PartialEq)]
struct Selection {
    view: View,
    depth_range: DepthRange,
    viewport: preview::Viewport,
    space: String,
    placement: Option<PlacementKey>,
}

struct RequestInFlight {
    id: u64,
    modes: Vec<Mode>,
    expires: Instant,
}

struct LiveView {
    selection: Selection,
    generation: u64,
    tiles: Vec<Tile>,
    in_flight: Option<RequestInFlight>,
    next_refresh: Instant,
}

impl LiveView {
    fn poll(&mut self, diagnostics: &mut Diagnostics, now: Instant) {
        let Some(waiting) = &mut self.in_flight else {
            return;
        };
        if diagnostics.job.is_some() {
            waiting.expires = now + TIMEOUT;
        }
        let response = diagnostics
            .preview_frame
            .take()
            .filter(|frame| {
                frame.request == waiting.id
                    && frame.preview.as_ref().is_some_and(|request| {
                        request.generation == self.generation
                            && request.viewport == self.selection.viewport
                            && request.viewport.matches(
                                Entity::from_bits(frame.camera.entity),
                                frame.camera.target_size.into(),
                                UVec2::from_array(frame.camera.viewport_origin)
                                    .extend(frame.camera.viewport_size[0])
                                    .extend(frame.camera.viewport_size[1]),
                            )
                    })
            })
            .map(Arc::new);
        if response.is_none() && now < waiting.expires {
            return;
        }
        for tile in &mut self.tiles {
            if !waiting.modes.contains(&tile.mode) {
                continue;
            }
            if let Some(frame) = response.as_ref()
                && let Some(plane) = frame.plane(tile.mode)
            {
                if matches!(plane.availability.status, Status::Pending | Status::Failed) {
                    tile.retry(plane.availability);
                } else {
                    tile.observe(plane.availability, now);
                    if plane.availability.status == Status::Ready
                        || tile.mode.world() && frame.world.is_some()
                    {
                        let slot = tile.textures.as_ref().map(|textures| {
                            let slot = tile.next_slot();
                            debug_assert!(
                                frame
                                    .preview
                                    .as_ref()
                                    .unwrap()
                                    .outputs
                                    .contains(&(tile.mode, textures[slot].target()))
                            );
                            slot
                        });
                        tile.current = Some(Presented {
                            frame: Arc::clone(frame),
                            slot,
                        });
                        debug!(request = frame.request, generation = self.generation, render_frame = frame.frame,
                            mode = tile.mode.code(), slot, eye_position = ?frame.camera.world_from_view[3],
                            "accepted editor view frame");
                    }
                }
            } else {
                tile.retry(Availability::new(
                    Status::Failed,
                    Some("the camera did not complete this viewport request in time"),
                ));
            }
        }
        diagnostics.cancel_preview();
        self.in_flight = None;
    }

    fn refresh(
        &mut self,
        diagnostics: &mut Diagnostics,
        contexts: &mut EguiContexts,
        images: &mut Assets<Image>,
        pixel: Option<UVec2>,
        now: Instant,
    ) {
        if self.in_flight.is_some() || diagnostics.job.is_some() || now < self.next_refresh {
            return;
        }
        let mut modes = Vec::new();
        let mut outputs = Vec::new();
        let viewport = self.selection.viewport;
        for tile in self.tiles.iter_mut().filter(|tile| tile.can_refresh(now)) {
            modes.push(tile.mode);
            if tile.mode.world() {
                continue;
            }
            let slot = tile.next_slot();
            let textures = tile.textures.get_or_insert_with(|| {
                std::array::from_fn(|_| {
                    preview::Texture::new(viewport.rect.size(), images, contexts)
                })
            });
            outputs.push((tile.mode, textures[slot].target()));
        }
        if modes.is_empty() {
            return;
        }
        let cadence = if modes.iter().any(|mode| preview::full_readback(*mode)) {
            POINT_REFRESH
        } else if modes.iter().any(|mode| mode.world()) {
            TABLE_REFRESH
        } else {
            REFRESH
        };
        let request = preview::Request {
            generation: self.generation,
            viewport,
            depth_range: self.selection.depth_range,
            pixel,
            outputs,
        };
        let id = diagnostics.submit_preview(modes.clone(), request);
        debug!(
            request = id,
            generation = self.generation,
            ?viewport,
            ?pixel,
            ?modes,
            "requested editor view frame"
        );
        self.in_flight = Some(RequestInFlight {
            id,
            modes,
            expires: now + TIMEOUT,
        });
        self.next_refresh = now + cadence;
    }
}

pub(crate) struct ViewMenu {
    view: View,
    depth_range: DepthRange,
    live: Option<LiveView>,
    generation: u64,
    last_pixel: Option<UVec2>,
    shadow_cascade: Option<u32>,
}

impl Default for ViewMenu {
    fn default() -> Self {
        Self {
            view: View::Scene,
            depth_range: DepthRange::default(),
            live: None,
            generation: 0,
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
            for (label, modes) in [
                ("Frame", Mode::DEFAULT.as_slice()),
                (
                    "Surface",
                    &[
                        Mode::BaseColor,
                        Mode::Roughness,
                        Mode::Metallic,
                        Mode::GeometricNormal,
                        Mode::ShadingNormal,
                    ],
                ),
                ("Lighting", Mode::LIGHTING.as_slice()),
                (
                    "Geometry",
                    &[
                        Mode::Wireframe,
                        Mode::Vertices,
                        Mode::VertexNormals,
                        Mode::VertexColor,
                        Mode::TriangleDensity,
                        Mode::Overdraw,
                    ],
                ),
                ("Open world", Mode::WORLD.as_slice()),
            ] {
                ui.menu_button(label, |ui| {
                    for &mode in modes {
                        ui.selectable_value(&mut self.view, View::Channel(mode), mode.label())
                            .on_hover_text(mode.source());
                    }
                    if self.view != previous {
                        ui.close_kind(egui::UiKind::Menu);
                    }
                });
            }
            ui.separator();
            for (label, modes, widget) in [
                (
                    "Compare frame tiles",
                    Mode::DEFAULT.as_slice(),
                    Some("tiles"),
                ),
                ("Compare surface tiles", Mode::SURFACE.as_slice(), None),
                ("Compare lighting tiles", Mode::LIGHTING.as_slice(), None),
                ("Compare geometry tiles", Mode::GEOMETRY.as_slice(), None),
                (
                    "Compare open-world tiles",
                    Mode::WORLD.as_slice(),
                    Some("world-tiles"),
                ),
            ] {
                let response =
                    ui.selectable_value(&mut self.view, View::Compare(label, modes), label);
                if let Some(widget) = widget {
                    note(widget, &response, ui.clip_rect());
                }
            }
            if self.view != previous {
                self.last_pixel = None;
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
        });
        note("menu", &response.response, ui.clip_rect());
        let save = ui.add_enabled(
            diagnostics.job.is_none(),
            egui::Button::new("Save frame capture"),
        );
        note("save", &save, ui.clip_rect());
        if save.clicked()
            && let Some(path) = diagnostics.editor_output.clone()
        {
            let modes = if self.view == View::Scene {
                vec![Mode::Final]
            } else {
                self.view.modes().to_vec()
            };
            diagnostics.start_capture(
                path,
                modes,
                self.depth_range,
                self.last_pixel.into_iter().collect(),
                false,
            );
        }
        if diagnostics.job.is_some() {
            ui.label("Saving next frame…");
        } else if let Some(saved) = &diagnostics.saved {
            match saved {
                Ok(path) => {
                    ui.label("Capture saved")
                        .on_hover_text(path.display().to_string());
                }
                Err(reason) => {
                    ui.label("Capture failed").on_hover_text(reason);
                }
            }
        }
        ui.label(self.view.label());
        if let Some(live) = &mut self.live
            && live.tiles.iter().any(|tile| tile.attempts >= ATTEMPTS)
            && ui.button("Retry View").clicked()
        {
            for tile in live
                .tiles
                .iter_mut()
                .filter(|tile| tile.attempts >= ATTEMPTS)
            {
                tile.attempts = 0;
                tile.state = Availability::pending("waiting for the next render frame");
            }
        }
    }

    pub(crate) fn draw(
        &mut self,
        context: &egui::Context,
        contexts: &mut EguiContexts,
        camera: Option<(Entity, &Camera)>,
        diagnostics: &mut Diagnostics,
        images: &mut Assets<Image>,
        stream: &Stream,
        space: &str,
        placement: Option<&PlacementKey>,
    ) {
        let viewport = camera.and_then(|(eye, camera)| {
            preview::Viewport::from_camera(eye, camera, context.pixels_per_point())
        });
        let Some(viewport) = viewport.filter(|_| self.view != View::Scene) else {
            if let Some(old) = self.live.take() {
                release(old, contexts);
                diagnostics.cancel_preview();
            }
            self.last_pixel = None;
            return;
        };

        let placement = placement.filter(|_| {
            self.view
                .modes()
                .iter()
                .copied()
                .any(preview::full_readback)
        });
        let now = Instant::now();
        if self.live.as_ref().is_none_or(|live| {
            live.selection.view != self.view
                || live.selection.depth_range != self.depth_range
                || live.selection.viewport != viewport
                || live.selection.space != space
                || live.selection.placement.as_ref() != placement
        }) {
            let mut next_refresh = now;
            if let Some(old) = self.live.take() {
                if old.selection.viewport != viewport {
                    next_refresh += REFRESH;
                }
                release(old, contexts);
            }
            diagnostics.cancel_preview();
            self.generation = self.generation.wrapping_add(1);
            self.live = Some(LiveView {
                selection: Selection {
                    view: self.view,
                    depth_range: self.depth_range,
                    viewport,
                    space: space.to_owned(),
                    placement: placement.cloned(),
                },
                generation: self.generation,
                tiles: self.view.modes().iter().copied().map(Tile::new).collect(),
                in_flight: None,
                next_refresh,
            });
            self.last_pixel = None;
            self.shadow_cascade = None;
        }
        let live = self.live.as_mut().expect("active View");
        let bounds = viewport.points();
        let size = viewport.rect.size();
        let hover = context.pointer_hover_pos().filter(|&pointer| {
            !context.any_popup_open()
                && context
                    .layer_id_at(pointer)
                    .is_none_or(|layer| layer.order == egui::Order::Background)
        });
        let tiles = live.tiles.len();
        let hovered = hover.and_then(|pointer| {
            live.tiles.iter().enumerate().find_map(|(index, tile)| {
                if tile.mode.world() {
                    return None;
                }
                sample_pixel(tile_rect(bounds, tiles, index), size, pointer)
                    .map(|pixel| (tile.mode, pixel))
            })
        });
        if let Some((_, pixel)) = hovered {
            self.last_pixel = Some(pixel);
        }
        live.poll(diagnostics, now);
        live.refresh(
            diagnostics,
            contexts,
            images,
            hovered.map(|(_, pixel)| pixel),
            now,
        );
        if let View::Channel(mode) = self.view
            && mode.world()
            && let Some(current) = &live.tiles[0].current
        {
            let frame = Arc::clone(&current.frame);
            let state = live.tiles[0].state;
            self.draw_world_table(context, bounds, &frame, mode, state);
            return;
        }

        let painter = context
            .layer_painter(egui::LayerId::background())
            .with_clip_rect(bounds);
        for (index, tile) in live.tiles.iter_mut().enumerate() {
            let rect = tile_rect(bounds, tiles, index);
            let title = if tile.mode == Mode::Depth {
                format!("{} · {}", tile.mode.label(), self.depth_range.label())
            } else {
                tile.mode.label().to_owned()
            };
            let mut lines = vec![title];
            if let Some(current) = &tile.current {
                let frame = &current.frame;
                let plane = frame
                    .plane(tile.mode)
                    .expect("accepted response has a plane");
                if let Some(slot) = current.slot
                    && let Some(textures) = &tile.textures
                {
                    if tile.painted != Some(frame.request) {
                        debug!(request = frame.request, render_frame = frame.frame, mode = tile.mode.code(),
                            texture = ?textures[slot].id(), ?rect, "painting editor view frame");
                        tile.painted = Some(frame.request);
                    }
                    painter.image(
                        textures[slot].id(),
                        rect,
                        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                        egui::Color32::WHITE,
                    );
                }
                lines[0].push_str(&format!(" · frame {}", frame.frame));
                if tile.state.status != Status::Ready {
                    lines.push(format!("Previous frame · {}", status_text(tile.state)));
                }
                if tile.mode.world()
                    && let Some(report) = &frame.world
                {
                    let visible_lines = (rect.height() / 16.).floor() as usize;
                    lines.extend(
                        report
                            .lines(tile.mode)
                            .into_iter()
                            .filter(|line| !line.starts_with("  "))
                            .take(visible_lines.saturating_sub(lines.len()))
                            .cloned(),
                    );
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
                if let Some((_, pixel)) = hovered.filter(|(mode, _)| tile.mode == *mode) {
                    if preview::full_readback(tile.mode)
                        || frame
                            .preview
                            .as_ref()
                            .is_some_and(|preview| preview.pixel == Some(pixel))
                    {
                        let pixel = geometry::marker_source(frame, plane, pixel);
                        let sample = frame.sample(plane, pixel);
                        let source = pixel + UVec2::from_array(frame.camera.viewport_origin);
                        lines.push(format!(
                            "Target {}, {} · {}",
                            source.x,
                            source.y,
                            describe(tile.mode, sample)
                        ));
                        if !preview::full_readback(tile.mode)
                            && let Some(key) = frame.placement_key(stream, pixel)
                        {
                            lines.push(key);
                        }
                    } else {
                        lines.push("Sampling cursor…".to_owned());
                    }
                }
            } else {
                lines.push(format!("Live scene · {}", status_text(tile.state)));
            }
            annotate(&painter.with_clip_rect(rect), rect, &lines);
        }
    }

    fn draw_world_table(
        &mut self,
        context: &egui::Context,
        viewport: egui::Rect,
        frame: &Frame,
        mode: Mode,
        state: Availability,
    ) {
        let Some((report, _)) = frame.world.as_ref().zip(frame.plane(mode)) else {
            return;
        };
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
                        if state.status != Status::Ready {
                            ui.label(status_text(state));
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

fn release(live: LiveView, contexts: &mut EguiContexts) {
    for textures in live.tiles.into_iter().filter_map(|tile| tile.textures) {
        for texture in textures {
            contexts.remove_image(texture.image.id());
        }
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

#[cfg(test)]
mod request_tests {
    use super::*;

    #[test]
    fn disabled_view_dependent_world_channels_can_recover() {
        let now = Instant::now();
        for mode in [Mode::ReflectionLod, Mode::ShadowLod] {
            let mut tile = Tile::new(mode);
            tile.observe(Availability::new(Status::Disabled, None), now);
            assert!(!tile.can_refresh(now));
            let later = now + WORLD_AVAILABILITY_REFRESH;
            assert!(tile.can_refresh(later));
            tile.observe(Availability::READY, later);
            assert!(tile.can_refresh(later));
        }
        let mut tile = Tile::new(Mode::Ao);
        tile.observe(Availability::new(Status::Disabled, None), now);
        assert!(!tile.can_refresh(now + WORLD_AVAILABILITY_REFRESH));
    }

    #[test]
    fn lost_or_mismatched_response_releases_only_its_live_channel() {
        let mut diagnostics = Diagnostics {
            request: None,
            latest: None,
            preview_request: None,
            preview_frame: None,
            saved: None,
            sequence: 0,
            editor_output: None,
            launch: Launch::default(),
            job: None,
            runtime_ids: false,
            completed: false,
            selecting_placement: false,
        };
        let eye = Entity::from_raw_u32(1).unwrap();
        let viewport = preview::Viewport {
            eye,
            target: UVec2::new(700, 500),
            rect: URect::from_corners(UVec2::new(0, 70), UVec2::new(450, 500)),
            scale: 1.25_f32.to_bits(),
        };
        let mut live = LiveView {
            selection: Selection {
                view: View::Compare("Frame", &Mode::DEFAULT),
                depth_range: DepthRange::default(),
                viewport,
                space: "observatory".to_owned(),
                placement: None,
            },
            generation: 3,
            tiles: vec![Tile::new(Mode::Final), Tile::new(Mode::Depth)],
            in_flight: None,
            next_refresh: Instant::now(),
        };
        let request = preview::Request {
            generation: live.generation,
            viewport,
            depth_range: DepthRange::default(),
            pixel: None,
            outputs: Vec::new(),
        };
        let now = Instant::now();
        for index in 0..ATTEMPTS {
            let id = diagnostics.submit_preview(vec![Mode::Final], request.clone());
            live.in_flight = Some(RequestInFlight {
                id,
                modes: vec![Mode::Final],
                expires: now + TIMEOUT,
            });
            if index == 0 {
                diagnostics.preview_frame = Some(Frame {
                    request: id,
                    frame: 2,
                    camera: CameraAtFrame {
                        name: "MainEye",
                        entity: eye.to_bits(),
                        space: live.selection.space.clone(),
                        world_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                        clip_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                        target_size: viewport.target.to_array(),
                        viewport_origin: [1, 70],
                        viewport_size: viewport.rect.size().to_array(),
                        main_pass_size: viewport.rect.size().to_array(),
                        exposure: 1.,
                    },
                    placement: None,
                    planes: vec![Plane {
                        mode: Mode::Final,
                        availability: Availability::READY,
                        source_frame: Some(2),
                        gi: None,
                        geometry: None,
                        words: Vec::new(),
                    }],
                    timing: None,
                    world: None,
                    preview: Some(request.clone()),
                });
                live.poll(&mut diagnostics, now);
                assert!(live.in_flight.is_some() && live.tiles[0].current.is_none());
            }
            live.poll(&mut diagnostics, now + TIMEOUT);
            assert!(live.in_flight.is_none() && diagnostics.preview_request.is_none());
        }
        assert!(!live.tiles[0].can_refresh(now));
        assert_eq!(live.tiles[0].state.status, Status::Failed);
        assert!(live.tiles[1].can_refresh(now));

        let live_id = diagnostics.submit_preview(vec![Mode::Depth], request);
        assert_eq!(diagnostics.next_request().unwrap().id, live_id);
        let save_id = diagnostics.submit(vec![Mode::Final]);
        diagnostics.cancel_preview();
        assert_eq!(diagnostics.next_request().unwrap().id, save_id);
    }
}
