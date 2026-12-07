use std::sync::Arc;

use bevy_egui::{EguiContexts, egui};
use mundus_records::PlacementKey;

use super::*;

const REFRESH: Duration = Duration::from_millis(100);
const TABLE_REFRESH: Duration = Duration::from_millis(220);
const AVAILABILITY_REFRESH: Duration = Duration::from_secs(1);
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
    pinned_logged: Option<u64>,
    map_mesh: Option<(u64, egui::Rect, egui::Shape)>,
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
            pinned_logged: None,
            map_mesh: None,
        }
    }

    fn can_refresh(&self, now: Instant) -> bool {
        self.attempts < ATTEMPTS
            && match self.state.status {
                Status::Disabled | Status::Unsupported => {
                    self.recheck_at.is_some_and(|time| now >= time)
                }
                _ => true,
            }
    }

    fn observe(&mut self, state: Availability, now: Instant) {
        self.state = state;
        self.attempts = 0;
        // Source availability can change with visibility or residency while
        // the camera, viewport and selected channel keep the same identity.
        self.recheck_at = matches!(state.status, Status::Disabled | Status::Unsupported)
            .then_some(now + AVAILABILITY_REFRESH);
    }

    fn retry(&mut self, state: Availability) {
        self.attempts += 1;
        self.state = if self.attempts >= ATTEMPTS {
            Availability::new(Status::Failed, state.reason)
        } else {
            state
        };
    }

    fn present_spatial(
        &mut self,
        frame: &Arc<Frame>,
        availability: Availability,
        shared_slot: Option<usize>,
        now: Instant,
    ) {
        if matches!(availability.status, Status::Pending | Status::Failed) {
            if self.attempts < ATTEMPTS {
                self.retry(availability);
            }
        } else {
            self.observe(availability, now);
        }
        let slot = shared_slot.filter(|_| availability.status == Status::Ready);
        if slot.is_none() {
            self.map_mesh = None;
        }
        self.current = Some(Presented {
            frame: Arc::clone(frame),
            slot,
        });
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
    shadow: Option<producers::ShadowKey>,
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
    scene_textures: Option<[preview::Texture; 2]>,
    scene_slot: Option<usize>,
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
        let spatial_slot = response.as_ref().and_then(|frame| {
            let textures = self.scene_textures.as_ref()?;
            let scene = frame.plane(Mode::Final)?;
            let slot = self.scene_slot.map_or(0, |slot| 1 - slot);
            (scene.availability.status == Status::Ready
                && scene.source_frame == Some(frame.frame)
                && frame.world.is_some()
                && frame
                    .preview
                    .as_ref()?
                    .outputs
                    .contains(&(Mode::Final, textures[slot].target())))
            .then_some(slot)
        });
        if let Some(slot) = spatial_slot {
            self.scene_slot = Some(slot);
        }
        for tile in &mut self.tiles {
            if !waiting.modes.contains(&tile.mode) {
                continue;
            }
            if let Some(frame) = response.as_ref()
                && let Some(plane) = frame.plane(tile.mode)
            {
                if tile.mode.spatial() {
                    tile.present_spatial(frame, plane.availability, spatial_slot, now);
                    if let Some(slot) = tile.current.as_ref().and_then(|current| current.slot) {
                        debug!(request = frame.request, generation = self.generation, render_frame = frame.frame,
                            mode = tile.mode.code(), slot, eye_position = ?frame.camera.world_from_view[3],
                            "accepted editor spatial frame");
                    }
                } else if tile.mode.producer_image() && plane.availability.status != Status::Ready {
                    if matches!(plane.availability.status, Status::Pending | Status::Failed) {
                        tile.retry(plane.availability);
                    } else {
                        tile.observe(plane.availability, now);
                    }
                    // Restore the live scene when a producer becomes unavailable.
                    tile.current = Some(Presented { frame: Arc::clone(frame), slot: None });
                } else if matches!(plane.availability.status, Status::Pending | Status::Failed) {
                    tile.retry(plane.availability);
                } else {
                    tile.observe(plane.availability, now);
                    if plane.availability.status == Status::Ready {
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
                if tile.mode.spatial() || tile.mode.producer_image() {
                    if let Some(presented) = &mut tile.current {
                        presented.slot = None;
                    }
                    tile.map_mesh = None;
                }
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
        // Spatial tiles share one background texture and switch its slot
        // together even when one table currently has no available producer.
        let refresh_spatial = self
            .tiles
            .iter()
            .any(|tile| tile.mode.spatial() && tile.can_refresh(now));
        for tile in self.tiles.iter_mut().filter(|tile| {
            if tile.mode.spatial() {
                refresh_spatial
            } else {
                tile.can_refresh(now)
            }
        }) {
            modes.push(tile.mode);
            if tile.mode.world() && !tile.mode.producer_image() {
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
        if refresh_spatial {
            let textures = self.scene_textures.get_or_insert_with(|| {
                std::array::from_fn(|_| {
                    preview::Texture::new(viewport.rect.size(), images, contexts)
                })
            });
            let slot = self.scene_slot.map_or(0, |slot| 1 - slot);
            outputs.push((Mode::Final, textures[slot].target()));
        }
        let cadence = if modes.iter().any(|mode| preview::full_readback(*mode)) {
            POINT_REFRESH
        } else if !refresh_spatial && modes.iter().any(|mode| mode.world()) {
            TABLE_REFRESH
        } else {
            REFRESH
        };
        let request = preview::Request {
            generation: self.generation,
            viewport,
            depth_range: self.selection.depth_range,
            pixel,
            shadow: self.selection.shadow,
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
    shadow: Option<producers::ShadowKey>,
    show_details: bool,
    pinned_group: Option<(String, world::GroupKey)>,
}

impl Default for ViewMenu {
    fn default() -> Self {
        Self {
            view: View::Scene,
            depth_range: DepthRange::default(),
            live: None,
            generation: 0,
            last_pixel: None,
            shadow: None,
            show_details: false,
            pinned_group: None,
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
                ("Open world", Mode::OPEN_WORLD.as_slice()),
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
                self.show_details = false;
                self.pinned_group = None;
                ui.close();
            }
            if matches!(self.view, View::Channel(mode) if mode.submission_table()) {
                if ui
                    .checkbox(&mut self.show_details, "Show submission table")
                    .changed()
                {
                    ui.close();
                }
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
        if self.view.modes().contains(&Mode::ShadowLod) {
            let frame = self.live.as_ref().and_then(|live| live.tiles.iter()
                .find(|tile| tile.mode == Mode::ShadowLod)?.current.as_ref().map(|current| &current.frame));
            let choices = frame.and_then(|frame| frame.world.as_ref())
                .map_or_else(Default::default, |report| report.shadow_choices());
            if !choices.is_empty() {
                let active = frame.and_then(|frame| match frame.plane(Mode::ShadowLod)?.producer {
                    Some(producers::Receipt::CasterDepth { key, .. }) => Some(key),
                    _ => None,
                });
                let text = self.shadow.or(active).map_or_else(|| "Light and cascade".into(), producers::ShadowKey::label);
                let choice = ui.menu_button(text, |ui| {
                    let before = self.shadow;
                    ui.selectable_value(&mut self.shadow, None, "First available layer");
                    for key in choices {
                        ui.selectable_value(&mut self.shadow, Some(key), key.label());
                    }
                    if self.shadow != before {
                        ui.close();
                    }
                });
                note("shadow-source", &choice.response, ui.clip_rect());
            }
        }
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
                self.shadow.filter(|_| self.view.modes().contains(&Mode::ShadowLod)).map(producers::ShadowChoice::Exact),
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
        let shadow = self.shadow.filter(|_| self.view.modes().contains(&Mode::ShadowLod));
        let now = Instant::now();
        if self.live.as_ref().is_none_or(|live| {
            live.selection.view != self.view
                || live.selection.depth_range != self.depth_range
                || live.selection.viewport != viewport
                || live.selection.space != space
                || live.selection.placement.as_ref() != placement
                || live.selection.shadow != shadow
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
                    shadow,
                },
                generation: self.generation,
                tiles: self.view.modes().iter().copied().map(Tile::new).collect(),
                in_flight: None,
                next_refresh,
                scene_textures: None,
                scene_slot: None,
            });
            self.last_pixel = None;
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
                if tile.mode.world() && !tile.mode.producer_image() {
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
            && mode.submission_table()
            && self.show_details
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
        let caster_request = live.tiles.iter().find(|tile| tile.mode == Mode::ShadowLod)
            .filter(|tile| tile.state.status == Status::Ready)
            .and_then(|tile| tile.current.as_ref())
            .filter(|current| current.slot.is_some())
            .map(|current| current.frame.request);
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
                let textures = if tile.mode.spatial() {
                    &live.scene_textures
                } else {
                    &tile.textures
                };
                if let Some(slot) = current.slot
                    && let Some(textures) = textures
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
                if (tile.mode.spatial() || tile.mode.producer_image()) && current.slot.is_none() {
                    lines.push(format!("Live scene · {}", status_text(tile.state)));
                } else {
                    lines[0].push_str(&format!(" · frame {}", frame.frame));
                    if tile.state.status != Status::Ready {
                        lines.push(format!("Previous frame · {}", status_text(tile.state)));
                    }
                }
                if let Some(receipt) = plane.producer.filter(|_| current.slot.is_some()) {
                    lines.extend(receipt.title_lines(frame.frame));
                    if let Some(report) = &frame.world
                        && let Some(witness) = report.shadow_witness(receipt)
                    {
                        lines.extend(witness.lines());
                        if let Some(map) = report.map(tile.mode) {
                            let [min, max] = producers::fit(Vec2::new(rect.width(), rect.height()), receipt.size());
                            let region = egui::Rect::from_min_max(
                                rect.min + egui::vec2(min.x, min.y),
                                rect.min + egui::vec2(max.x, max.y),
                            );
                            draw_comparison(&painter, rect, region, map, "Caster source bounds");
                        }
                    }
                    annotate_footer(&painter.with_clip_rect(rect), rect, receipt.legend());
                }
                if tile.mode.spatial()
                    && current.slot.is_some()
                    && let Some(report) = &frame.world
                    && let Some(map) = report.map(tile.mode)
                {
                    if tile
                        .map_mesh
                        .as_ref()
                        .is_none_or(|(request, cached_rect, _)| {
                            *request != frame.request || *cached_rect != rect
                        })
                    {
                        let started = Instant::now();
                        let mut mesh = egui::Mesh::default();
                        for &mark in &map.marks {
                            add_mark(&mut mesh, map, mark, rect, false);
                        }
                        debug!(
                            request = frame.request,
                            render_frame = frame.frame,
                            mode = tile.mode.code(),
                            marks = map.marks.len(),
                            projection_cpu_us = map.projection_cpu_us,
                            mesh_cpu_us = started.elapsed().as_micros(),
                            vertices = mesh.vertices.len(),
                            "prepared editor spatial overlay"
                        );
                        tile.map_mesh = Some((frame.request, rect, egui::Shape::mesh(mesh)));
                    }
                    if let Some((_, _, mesh)) = &tile.map_mesh {
                        painter.with_clip_rect(rect).add(mesh.clone());
                    }
                    if tile.mode == Mode::MainLod
                        && caster_request == Some(frame.request)
                        && let Some(map) = report.main_shadow_witness()
                    {
                        draw_comparison(&painter, rect, rect, map, "Main source bounds");
                    }
                    let pointer = hover.filter(|&pointer| rect.contains(pointer));
                    let hovered = pointer.and_then(|pointer| {
                        let pixel = Vec2::new(pointer.x - rect.left(), pointer.y - rect.top());
                        map.hit(pixel, Vec2::new(rect.width(), rect.height()))
                    });
                    if tile.mode == Mode::MainLod && pointer.is_some()
                        && !context.egui_wants_keyboard_input()
                        && context.input(|input| input.events.iter().any(|event| matches!(event,
                            egui::Event::Key { key: egui::Key::P, pressed: true, repeat: false, modifiers, .. } if modifiers.is_none()
                        )))
                    {
                        self.pinned_group = if self.pinned_group.is_some() {
                            None
                        } else {
                            hovered.and_then(|mark| report.group_key(mark))
                                .map(|key| (frame.camera.space.clone(), key))
                        };
                    }
                    let mark = if tile.mode == Mode::MainLod {
                        if let Some((space, key)) = &self.pinned_group {
                            let mark = (space == &frame.camera.space)
                                .then(|| report.pinned_mark(key))
                                .flatten();
                            if mark.is_none() {
                                lines.push(
                                    "Pinned group · no matching footprint in this frame".to_owned(),
                                );
                            }
                            mark
                        } else {
                            hovered
                        }
                    } else {
                        hovered
                    };
                    if let Some(mark) = mark {
                        if tile.mode == Mode::MainLod
                            && self.pinned_group.is_some()
                            && tile.pinned_logged != Some(frame.request)
                        {
                            report.log_pinned_mark(mark, frame.request);
                            tile.pinned_logged = Some(frame.request);
                        }
                        let mut mesh = egui::Mesh::default();
                        add_mark(&mut mesh, map, mark, rect, true);
                        painter.with_clip_rect(rect).add(egui::Shape::mesh(mesh));
                        if let Some(description) = report.mark_label(mark) {
                            let prefix =
                                if tile.mode == Mode::MainLod && self.pinned_group.is_some() {
                                    "Pinned · "
                                } else {
                                    ""
                                };
                            lines.push(format!("{prefix}{description}"));
                        }
                    }
                    if tile.mode == Mode::MainLod {
                        lines.push(if self.pinned_group.is_some() {
                            "P clears pin".to_owned()
                        } else {
                            "Hover a group · P pins it".to_owned()
                        });
                    }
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
                        if let Some(receipt) = plane.producer {
                            if let Some(texel) = producers::texel(pixel, frame.size(), receipt.size()) {
                                lines.push(format!("Source {}, {} · {}", texel.x, texel.y, describe(tile.mode, sample)));
                            }
                        } else {
                            lines.push(format!("Target {}, {} · {}", source.x, source.y, describe(tile.mode, sample)));
                        }
                        if !tile.mode.producer_image() && !preview::full_readback(tile.mode)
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
            let clipped = painter.with_clip_rect(rect);
            annotate(&clipped, rect, &lines);
            if tile.mode.spatial() {
                draw_legend(&clipped, rect, tile.mode);
            }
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
        let receipt = frame.plane(mode).and_then(|plane| plane.producer);
        let shadow = match receipt {
            Some(producers::Receipt::CasterDepth { key, .. }) => Some(key),
            _ if mode == Mode::ShadowLod => self.shadow,
            _ => None,
        };
        egui::Area::new(egui::Id::new("open-world diagnostic frame"))
            .fixed_pos(viewport.min)
            .order(egui::Order::Middle)
            .show(context, |ui| {
                ui.set_clip_rect(viewport);
                egui::Frame::central_panel(ui.style())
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
                        if let Some(receipt) = receipt {
                            for line in receipt.title_lines(frame.frame) {
                                ui.label(line);
                            }
                            if let Some(witness) = report.shadow_witness(receipt) {
                                for line in witness.lines() {
                                    ui.label(line);
                                }
                            }
                        } else if !mode.producer_image() {
                            for line in details.iter().filter(|line| !line.starts_with("  ")).take(8) {
                                ui.label(line);
                            }
                        }
                        ui.separator();
                        let count = if mode.producer_image() && receipt.is_none() { 0 } else { report.detail_count(mode, shadow) };
                        let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
                        egui::ScrollArea::vertical()
                            .id_salt((mode.code(), shadow.map(|key| (key.light, key.cascade, key.layer))))
                            .show_rows(ui, row_height, count, |ui, rows| {
                                for i in rows {
                                    if let Some(row) = report.detail_row(mode, shadow, i) {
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
    for textures in live
        .scene_textures
        .into_iter()
        .chain(live.tiles.into_iter().filter_map(|tile| tile.textures))
    {
        for texture in textures {
            contexts.remove_image(texture.image.id());
        }
    }
}

fn add_mark(
    mesh: &mut egui::Mesh,
    map: &spatial::Map,
    mark: spatial::Mark,
    rect: egui::Rect,
    selected: bool,
) {
    let style = mark.class.style();
    let [r, g, b] = style.rgb;
    let color = egui::Color32::from_rgba_unmultiplied(r, g, b, if selected { 255 } else { 205 });
    let size = Vec2::new(rect.width(), rect.height());
    let width = if selected { 3.5 } else { style.width };
    for edge in map.edges(mark) {
        for [start, end] in spatial::strokes(edge.map(|point| point * size), style.dashed) {
            let normal = (end - start).perp().normalize_or_zero() * (width * 0.5);
            let first = mesh.vertices.len() as u32;
            for point in [start + normal, start - normal, end - normal, end + normal] {
                mesh.colored_vertex(rect.min + egui::vec2(point.x, point.y), color);
            }
            mesh.add_triangle(first, first + 1, first + 2);
            mesh.add_triangle(first, first + 2, first + 3);
        }
    }
}

fn draw_comparison(
    painter: &egui::Painter,
    tile: egui::Rect,
    projection: egui::Rect,
    map: &spatial::Map,
    label: &str,
) {
    let Some(&mark) = map.marks.first() else { return };
    let painter = painter.with_clip_rect(tile);
    let mut mesh = egui::Mesh::default();
    add_mark(&mut mesh, map, mark, projection, true);
    painter.add(egui::Shape::mesh(mesh));
    let [min, max] = mark.screen_bounds.map(|[x, y]| {
        projection.min + egui::vec2(x * projection.width(), y * projection.height())
    });
    let text = painter.layout_no_wrap(label.to_owned(), egui::FontId::proportional(12.), egui::Color32::WHITE);
    let box_size = text.size() + egui::vec2(12., 6.);
    let right = max.x + box_size.x + 22. <= tile.right();
    let anchor = egui::pos2(if right { max.x } else { min.x }, min.y);
    let requested = egui::pos2(if right { anchor.x + 20. } else { anchor.x - 20. - box_size.x }, anchor.y - box_size.y - 12.);
    let start = requested.max(tile.min + egui::vec2(4., 4.))
        .min((tile.max - box_size - egui::vec2(4., 4.)).max(tile.min));
    let label = egui::Rect::from_min_size(start, box_size);
    let to = egui::pos2(if right { label.left() } else { label.right() }, label.center().y);
    painter.line_segment([anchor, to], egui::Stroke::new(4., egui::Color32::from_black_alpha(225)));
    let [r, g, b] = mark.class.style().rgb;
    painter.line_segment([anchor, to], egui::Stroke::new(1.5, egui::Color32::from_rgb(r, g, b)));
    painter.rect_filled(label, 3., egui::Color32::from_black_alpha(230));
    painter.galley(label.min + egui::vec2(6., 3.), text, egui::Color32::WHITE);
}

fn draw_legend(painter: &egui::Painter, rect: egui::Rect, mode: Mode) {
    let (title, entries) = spatial::legend(mode);
    let font = egui::FontId::proportional(12.);
    let text_color = egui::Color32::from_gray(233);
    let title = painter.layout_no_wrap(title.to_owned(), font.clone(), text_color);
    let mut x = 0.;
    let mut y = 16.;
    let mut width = title.size().x;
    let mut labels = Vec::new();
    for entry in entries {
        let style = entry.style();
        let label = painter.layout_no_wrap(style.label.to_owned(), font.clone(), text_color);
        let item_width = 23. + label.size().x;
        if x > 0. && x + item_width > rect.width() - 24. {
            x = 0.;
            y += 16.;
        }
        labels.push((egui::vec2(x, y), style, label));
        width = width.max(x + item_width);
        x += item_width + 10.;
    }
    let origin = egui::pos2(
        rect.left() + 10.,
        (rect.bottom() - y - 25.).max(rect.top() + 2.),
    );
    painter.rect_filled(
        egui::Rect::from_min_size(origin - egui::vec2(4., 3.), egui::vec2(width + 8., y + 22.)),
        4.,
        egui::Color32::from_black_alpha(218),
    );
    painter.galley(origin, title, text_color);
    for (offset, style, label) in labels {
        let start = origin + offset + egui::vec2(0., 8.);
        let [r, g, b] = style.rgb;
        let color = egui::Color32::from_rgb(r, g, b);
        for [a, b] in spatial::strokes([Vec2::ZERO, Vec2::new(17., 0.)], style.dashed) {
            painter.line_segment(
                [start + egui::vec2(a.x, a.y), start + egui::vec2(b.x, b.y)],
                egui::Stroke::new(style.width, color),
            );
        }
        painter.galley(origin + offset + egui::vec2(21., 0.), label, text_color);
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
        Some(Value::Scalar(value)) if mode == Mode::ShadowLod => format!("reverse-Z depth {value:.5}"),
        Some(Value::Reflection(sample)) => format!("{:.2} m opaque depth", sample.depth_m),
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

fn annotate_footer(painter: &egui::Painter, tile: egui::Rect, text: &str) {
    let galley = painter.layout(text.to_owned(), egui::FontId::proportional(12.), egui::Color32::WHITE, tile.width().max(20.) - 20.);
    let pos = egui::pos2(tile.left() + 8., tile.bottom() - galley.size().y - 10.);
    let background = egui::Rect::from_min_size(pos, galley.size() + egui::vec2(12., 6.));
    painter.rect_filled(background, 3., egui::Color32::from_black_alpha(220));
    painter.galley(pos + egui::vec2(6., 3.), galley, egui::Color32::WHITE);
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
    fn unavailable_channels_can_recover_without_a_view_change() {
        let now = Instant::now();
        for (mode, status) in [
            (Mode::ReflectionLod, Status::Disabled),
            (Mode::Wireframe, Status::Unsupported),
        ] {
            let mut tile = Tile::new(mode);
            tile.observe(Availability::new(status, None), now);
            assert!(!tile.can_refresh(now));
            let later = now + AVAILABILITY_REFRESH;
            assert!(tile.can_refresh(later));
            tile.observe(Availability::READY, later);
            assert!(tile.can_refresh(later));
            assert_eq!(tile.state.status, Status::Ready);
        }
    }

    #[test]
    fn unavailable_spatial_tile_releases_shared_image_but_keeps_report_frame() {
        let now = Instant::now();
        let frame = |request| Arc::new(Frame {
            request,
            frame: request as u32,
            camera: CameraAtFrame {
                name: "MainEye",
                entity: 0,
                space: "observatory".to_owned(),
                world_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                clip_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                target_size: [700, 500],
                viewport_origin: [0, 70],
                viewport_size: [450, 430],
                main_pass_size: [450, 430],
                exposure: 1.,
            },
            placement: None,
            planes: Vec::new(),
            timing: None,
            world: None,
            preview: None,
        });
        let mut main = Tile::new(Mode::MainLod);
        let mut terrain = Tile::new(Mode::TerrainResidency);
        for tile in [&mut main, &mut terrain] {
            tile.present_spatial(&frame(1), Availability::READY, Some(0), now);
            assert_eq!(tile.current.as_ref().unwrap().slot, Some(0));
        }

        for (frame_id, slot, status) in [(2, 1, Status::Disabled), (3, 0, Status::Pending)] {
            let frame = frame(frame_id);
            main.present_spatial(&frame, Availability::READY, Some(slot), now);
            terrain.present_spatial(&frame, Availability::new(status, None), Some(slot), now);
            assert_eq!(main.current.as_ref().unwrap().slot, Some(slot));
            let unavailable = terrain.current.as_ref().unwrap();
            assert_eq!(unavailable.slot, None);
            assert!(Arc::ptr_eq(&unavailable.frame, &frame));
        }
        let recovered = frame(4);
        terrain.present_spatial(&recovered, Availability::READY, Some(1), now);
        assert_eq!(terrain.current.as_ref().unwrap().slot, Some(1));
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
                shadow: None,
            },
            generation: 3,
            tiles: vec![Tile::new(Mode::Final), Tile::new(Mode::Depth)],
            in_flight: None,
            next_refresh: Instant::now(),
            scene_textures: None,
            scene_slot: None,
        };
        let request = preview::Request {
            generation: live.generation,
            viewport,
            depth_range: DepthRange::default(),
            pixel: None,
            shadow: None,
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
                        producer: None,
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
        let save_id = diagnostics.submit(vec![Mode::Final], None);
        diagnostics.cancel_preview();
        assert_eq!(diagnostics.next_request().unwrap().id, save_id);
    }
}
