use std::sync::Arc;

use bevy_egui::{EguiContexts, egui};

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
    direct_texture: Option<preview::Texture>,
    current: Option<Presented>,
    state: Availability,
    recheck_at: Option<Instant>,
    attempts: u8,
    painted: Option<u64>,
    pinned_logged: Option<u64>,
    map_overlay: Option<overlay::Overlay>,
}

impl Tile {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            textures: None,
            direct_texture: None,
            current: None,
            state: Availability::pending("waiting for the next render frame"),
            recheck_at: None,
            attempts: 0,
            painted: None,
            pinned_logged: None,
            map_overlay: None,
        }
    }

    fn can_refresh(&self, now: Instant) -> bool {
        self.attempts < ATTEMPTS && self.recheck_at.is_none_or(|time| now >= time)
    }

    fn observe(&mut self, state: Availability, now: Instant) {
        self.state = state;
        self.attempts = 0;
        // An acknowledged unavailable source can change with visibility or residency.
        self.recheck_at = (state.status != Status::Ready).then_some(now + AVAILABILITY_REFRESH);
    }

    fn retry(&mut self, reason: &'static str, now: Instant) {
        self.attempts += 1;
        self.state = if self.attempts >= ATTEMPTS {
            Availability::new(Status::Failed, Some(reason))
        } else {
            Availability::pending(reason)
        };
        self.recheck_at = Some(now + REFRESH);
        self.current = None;
        self.map_overlay = None;
    }

    fn retry_manually(&mut self) {
        self.state = Availability::pending("waiting for the next render frame");
        self.attempts = 0;
        self.recheck_at = None;
    }

    fn present(
        &mut self,
        frame: &Arc<Frame>,
        availability: Availability,
        slot: Option<usize>,
        now: Instant,
    ) {
        self.observe(availability, now);
        let slot = slot.filter(|_| availability.status == Status::Ready);
        if slot.is_none() {
            self.map_overlay = None;
        }
        self.current = Some(Presented {
            frame: Arc::clone(frame),
            slot,
        });
    }

    fn displayed(&self) -> Option<&Frame> {
        self.current
            .as_ref()
            .filter(|current| current.slot.is_some())
            .map(|current| current.frame.as_ref())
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
    ranges: DisplayRanges,
    viewport: preview::Viewport,
    space: String,
    placement: Option<GeometryPlacement<'static>>,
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
    fn shared_main_eye_frame(&self) -> Option<u32> {
        let first = self.tiles.first()?.displayed()?;
        self.tiles
            .iter()
            .all(|tile| {
                tile.displayed().is_some_and(|frame| {
                    frame.request == first.request
                        && frame.frame == first.frame
                        && frame
                            .plane(tile.mode)
                            .is_some_and(|plane| frame.is_current_main_eye(plane))
                })
            })
            .then_some(first.frame)
    }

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
                            && request.viewport.matches_frame(&frame.camera)
                            && frame.camera.space == self.selection.space
                            && frame.selected_placement == self.selection.placement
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
            if preview::current_camera(tile.mode) {
                // The compositor keeps updating the tile while its sparse
                // probe waits, retries or reports a transport failure.
                match response.as_ref().and_then(|frame| frame.plane(tile.mode).map(|plane| (frame, plane))) {
                    Some((frame, plane)) if plane.availability.status != Status::Failed => {
                        tile.observe(plane.availability, now);
                        tile.current = Some(Presented { frame: Arc::clone(frame), slot: None });
                    }
                    Some((_, plane)) => tile.retry(
                        plane.availability.reason.unwrap_or("render diagnostic probe failed"), now,
                    ),
                    None => tile.retry("the camera did not complete this probe request in time", now),
                }
                continue;
            }
            let Some((frame, plane)) = response
                .as_ref()
                .and_then(|frame| frame.plane(tile.mode).map(|plane| (frame, plane)))
            else {
                tile.retry(
                    "the camera did not complete this viewport request in time",
                    now,
                );
                continue;
            };
            if plane.availability.status == Status::Failed {
                tile.retry(
                    plane
                        .availability
                        .reason
                        .unwrap_or("render diagnostic pass failed"),
                    now,
                );
                continue;
            }
            let slot = if tile.mode.spatial() {
                spatial_slot
            } else {
                tile.textures.as_ref().and_then(|textures| {
                    let slot = tile.next_slot();
                    frame
                        .preview
                        .as_ref()?
                        .outputs
                        .contains(&(tile.mode, textures[slot].target()))
                        .then_some(slot)
                })
            };
            if plane.availability.status == Status::Ready && slot.is_none() {
                tile.retry(
                    "completed request did not bind the diagnostic display texture",
                    now,
                );
                continue;
            }
            tile.present(frame, plane.availability, slot, now);
            if let Some(slot) = tile.current.as_ref().and_then(|current| current.slot) {
                if tile.mode.spatial() {
                    debug!(request = frame.request, generation = self.generation, render_frame = frame.frame,
                        mode = tile.mode.code(), slot, eye_position = ?frame.camera.world_from_view[3],
                        "accepted editor spatial frame");
                } else {
                    debug!(request = frame.request, generation = self.generation, render_frame = frame.frame,
                        mode = tile.mode.code(), slot, eye_position = ?frame.camera.world_from_view[3],
                        "accepted editor view frame");
                }
            } else {
                debug!(
                    request = frame.request,
                    generation = self.generation,
                    render_frame = frame.frame,
                    mode = tile.mode.code(),
                    status = plane.availability.status.label(),
                    reason = plane.availability.reason,
                    "editor view source unavailable"
                );
            }
        }
        diagnostics.cancel_preview();
        self.in_flight = None;
    }

    fn activate_current(
        &mut self,
        diagnostics: &mut Diagnostics,
        contexts: &mut EguiContexts,
        images: &mut Assets<Image>,
    ) {
        if diagnostics.active_preview.as_ref().is_some_and(|active| active.generation == self.generation) {
            return;
        }
        let viewport = self.selection.viewport;
        let count = self.tiles.len();
        let outputs = self.tiles.iter_mut().enumerate().filter_map(|(index, tile)| {
            if !preview::current_camera(tile.mode) {
                return None;
            }
            let size = viewport.tile(count, index).size();
            if size.min_element() == 0 {
                return None;
            }
            let target = (count != 1 || tile.mode != Mode::Final).then(|| {
                tile.direct_texture.get_or_insert_with(|| preview::Texture::new(size, images, contexts)).target()
            });
            Some((tile.mode, target))
        }).collect::<Vec<_>>();
        diagnostics.active_preview = (!outputs.is_empty()).then_some(preview::Active {
            generation: self.generation,
            viewport,
            ranges: self.selection.ranges,
            space: self.selection.space.clone(),
            outputs,
        });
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
        let count = self.tiles.len();
        for (index, tile) in self.tiles.iter_mut().enumerate().filter(|(_, tile)| tile.can_refresh(now)) {
            let size = viewport.tile(count, index).size();
            if size.min_element() == 0 { continue; }
            if preview::current_camera(tile.mode) {
                if pixel.is_some() { modes.push(tile.mode); }
                continue;
            }
            modes.push(tile.mode);
            if tile.mode.world() && !tile.mode.producer_image() {
                continue;
            }
            let slot = tile.next_slot();
            let textures = tile.textures.get_or_insert_with(|| {
                std::array::from_fn(|_| {
                    preview::Texture::new(size, images, contexts)
                })
            });
            outputs.push((tile.mode, textures[slot].target()));
        }
        if modes.is_empty() {
            return;
        }
        if refresh_spatial {
            let size = self.tiles.iter().enumerate()
                .filter(|(_, tile)| tile.mode.spatial())
                .map(|(index, _)| viewport.tile(count, index).size())
                .fold(UVec2::ZERO, UVec2::max);
            let textures = self.scene_textures.get_or_insert_with(|| {
                std::array::from_fn(|_| preview::Texture::new(size, images, contexts))
            });
            let slot = self.scene_slot.map_or(0, |slot| 1 - slot);
            outputs.push((Mode::Final, textures[slot].target()));
        }
        let cadence = if modes.iter().any(|mode| preview::selected_points(*mode)) {
            POINT_REFRESH
        } else if !refresh_spatial && modes.iter().any(|mode| mode.world()) {
            TABLE_REFRESH
        } else {
            REFRESH
        };
        let request = preview::Request {
            generation: self.generation,
            viewport,
            ranges: self.selection.ranges,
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
    ranges: DisplayRanges,
    live: Option<LiveView>,
    generation: u64,
    last_hover: Option<EditorProbe>,
    pinned_probe: Option<EditorProbe>,
    save_requested: bool,
    shadow: Option<producers::ShadowKey>,
    show_details: bool,
    pinned_group: Option<(String, world::GroupKey)>,
}

impl Default for ViewMenu {
    fn default() -> Self {
        Self {
            view: View::Scene,
            ranges: DisplayRanges::default(),
            live: None,
            generation: 0,
            last_hover: None,
            pinned_probe: None,
            save_requested: false,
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
            let live = ui.selectable_value(&mut self.view, View::Scene, "Live scene");
            note("live", &live, ui.clip_rect());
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
                let menu = ui.menu_button(label, |ui| {
                    for &mode in modes {
                        let choice = ui.selectable_value(&mut self.view, View::Channel(mode), mode.label())
                                                        .on_hover_ui(|ui| {
                                let contract = mode.contract();
                                ui.label(contract.source);
                                ui.label(contract.applies_to);
                                ui.label(contract.zero_or_clear);
                                ui.label(contract.missing);
                            });
                        note(mode.code(), &choice, ui.clip_rect());
                    }
                    if self.view != previous {
                        ui.close_kind(egui::UiKind::Menu);
                    }
                });
                let menu_widget = match label {
                    "Frame" => "frame-channels",
                    "Surface" => "surface-channels",
                    "Lighting" => "lighting-channels",
                    "Geometry" => "geometry-channels",
                    _ => "world-channels",
                };
                note(menu_widget, &menu.response, ui.clip_rect());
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
                self.clear_probe();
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
        if self.view.modes().iter().any(|&mode| self.ranges.endpoints(mode).is_some()) {
            let (range, _) = egui::containers::menu::MenuButton::new("Display range")
                .config(
                    egui::containers::menu::MenuConfig::default()
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
                )
                .ui(ui, |ui| {
                    if self.view.modes().contains(&Mode::Depth) {
                        ui.label("Linear depth (m)");
                        let mut near = self.ranges.depth.near;
                        let mut far = self.ranges.depth.far;
                        let min = ui.add(egui::DragValue::new(&mut near).speed(1.).prefix("Near "));
                        note("depth-near", &min, ui.clip_rect());
                        let max = ui.add(egui::DragValue::new(&mut far).speed(10.).prefix("Far "));
                        note("depth-far", &max, ui.clip_rect());
                        if (min.changed() || max.changed()) && let Ok(range) = DepthRange::new(near, far) {
                            self.ranges.depth = range;
                        }
                        ui.horizontal_wrapped(|ui| {
                            for range in DepthRange::PRESETS {
                                let response = ui.selectable_value(&mut self.ranges.depth, range, range.label());
                                if range.far == 1000. {
                                    note("depth-1000", &response, ui.clip_rect());
                                } else if range.far == 2500. {
                                    note("depth-2500", &response, ui.clip_rect());
                                }
                            }
                        });
                    }
                    if self.view.modes().contains(&Mode::TriangleDensity) {
                        let density = ui.add(egui::DragValue::new(&mut self.ranges.density_max)
                            .speed(0.0001)
                            .range(0.000001..=1000000.)
                            .custom_formatter(|value, _| DisplayRanges::density_limit_label(value))
                            .prefix("Density white at ")
                            .suffix(" px⁻²"));
                        note("density-max", &density, ui.clip_rect());
                    }
                    if self.view.modes().contains(&Mode::Overdraw) {
                        let overdraw = ui.add(egui::DragValue::new(&mut self.ranges.overdraw_max)
                            .speed(1.)
                            .range(1..=(1 << 24))
                            .prefix("Overdraw white at ")
                            .suffix(" layers/pixel"));
                        note("overdraw-max", &overdraw, ui.clip_rect());
                    }
                });
            note("display-range", &range, ui.clip_rect());
        }
        let save = ui.add_enabled(
            diagnostics.job.is_none(),
            egui::Button::new("Save frame capture"),
        );
        note("save", &save, ui.clip_rect());
        self.save_requested |= save.clicked();
        if self.pinned_probe.is_some() {
            if ui
                .button("Clear probe")
                .on_hover_text("Release the pinned channel and pixel")
                .clicked()
            {
                self.pinned_probe = None;
            }
        } else if self
            .view
            .modes()
            .iter()
            .any(|mode| !mode.world() || mode.producer_image())
        {
            ui.label("Shift+P pins probe")
                .on_hover_text("Hover a channel to pin its pixel for Save frame capture");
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
                tile.retry_manually();
            }
        }
    }

    fn clear_probe(&mut self) {
        self.last_hover = None;
        self.pinned_probe = None;
    }

    fn start_save(
        &mut self,
        diagnostics: &mut Diagnostics,
        viewport: preview::Viewport,
        space: &str,
    ) {
        let Some(path) = diagnostics.editor_output.clone() else {
            return;
        };
        let modes = if self.view == View::Scene {
            vec![Mode::Final]
        } else {
            self.view.modes().to_vec()
        };
        let selected_placement = self.live.as_mut().and_then(|live| {
            live.in_flight = None;
            diagnostics.cancel_preview();
            live.selection.placement.clone()
        });
        let shadow = self.shadow.filter(|_| modes.contains(&Mode::ShadowLod));
        diagnostics.start_capture(
            path,
            modes,
            self.ranges,
            CaptureControls::Editor(EditorCapture {
                viewport,
                space: space.to_owned(),
                selected_placement,
                probe: self.pinned_probe.or(self.last_hover),
            }),
            shadow.map(producers::ShadowChoice::Exact),
            false,
        );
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
        placement: Option<GeometryPlacement<'_>>,
    ) {
        let save_requested = std::mem::take(&mut self.save_requested);
        let viewport = camera.and_then(|(eye, camera)| {
            preview::Viewport::from_camera(eye, camera, context.pixels_per_point())
        });
        let Some(viewport_for_view) = viewport.filter(|_| self.view != View::Scene) else {
            diagnostics.active_preview = None;
            if let Some(old) = self.live.take() {
                release(old, contexts);
                diagnostics.cancel_preview();
            }
            self.clear_probe();
            if save_requested {
                if let Some(viewport) = viewport {
                    self.start_save(diagnostics, viewport, space);
                } else {
                    diagnostics.saved = Some(Err("main camera viewport is unavailable".to_owned()));
                }
            }
            return;
        };
        let viewport = viewport_for_view;

        let placement = placement.filter(|_| {
            self.view
                .modes()
                .iter()
                .copied()
                .any(preview::selected_points)
        });
        let shadow = self.shadow.filter(|_| self.view.modes().contains(&Mode::ShadowLod));
        let now = Instant::now();
        let probe_context_changed = self.live.as_ref().is_none_or(|live| {
            live.selection.view != self.view
                || live.selection.viewport != viewport
                || live.selection.space != space
                || live.selection.placement.as_ref() != placement.as_ref()
                || live.selection.shadow != shadow
        });
        let selection_changed = probe_context_changed
            || self.live.as_ref().is_some_and(|live| live.selection.ranges != self.ranges);
        if selection_changed {
            let mut next_refresh = now;
            if let Some(old) = self.live.take() {
                if old.selection.viewport != viewport {
                    next_refresh += REFRESH;
                }
                release(old, contexts);
            }
            diagnostics.cancel_preview();
            diagnostics.active_preview = None;
            self.generation = self.generation.wrapping_add(1);
            self.live = Some(LiveView {
                selection: Selection {
                    view: self.view,
                    ranges: self.ranges,
                    viewport,
                    space: space.to_owned(),
                    placement: placement.map(GeometryPlacement::into_owned),
                    shadow,
                },
                generation: self.generation,
                tiles: self.view.modes().iter().copied().map(Tile::new).collect(),
                in_flight: None,
                next_refresh,
                scene_textures: None,
                scene_slot: None,
            });
        }
        if save_requested {
            if probe_context_changed && (self.pinned_probe.is_some() || self.last_hover.is_some()) {
                diagnostics.saved = Some(Err(
                    "view, camera, viewport or space changed before saving the probe".to_owned(),
                ));
            } else {
                self.start_save(diagnostics, viewport, space);
            }
        }
        if probe_context_changed {
            self.clear_probe();
        }
        let live = self.live.as_mut().expect("active View");
        let bounds = viewport.points();
        live.activate_current(diagnostics, contexts, images);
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
                viewport.sample(viewport.tile(tiles, index), pointer).map(|pixel| Probe {
                    mode: tile.mode,
                    pixel,
                })
            })
        });
        live.poll(diagnostics, now);
        let presented = |mode: Mode| diagnostics.presented_previews.iter().find(|frame| {
            frame.generation == live.generation && frame.mode == mode
        });
        let hover_probe = hovered.map(|point| {
            let frame = live
                .tiles
                .iter()
                .find(|tile| tile.mode == point.mode)
                .and_then(Tile::displayed);
            EditorProbe {
                point,
                pinned: false,
                displayed_frame: frame.map(|frame| frame.frame).or_else(|| {
                    presented(point.mode).filter(|frame| frame.availability.status == Status::Ready).map(|frame| frame.frame)
                }),
                producer: frame.and_then(|frame| {
                    ProducerProbe::at(frame, frame.plane(point.mode)?, point.pixel)
                }),
            }
        });
        if let Some(probe) = hover_probe {
            if self.pinned_probe.is_none() {
                self.last_hover = Some(probe);
            }
        }
        if hover.is_some()
            && !context.egui_wants_keyboard_input()
            && context.input(|input| {
                input.events.iter().any(|event| matches!(event,
                egui::Event::Key { key: egui::Key::P, pressed: true, repeat: false, modifiers, .. }
                    if *modifiers == egui::Modifiers::SHIFT
            ))
            })
        {
            if self.pinned_probe.is_some() {
                self.pinned_probe = None;
            } else if let Some(mut probe) = hover_probe
                && (!probe.point.mode.producer_image() || probe.producer.is_some())
            {
                probe.pinned = true;
                debug!(mode = probe.point.mode.code(), pixel = ?probe.point.pixel,
                    displayed_frame = probe.displayed_frame, "pinned editor probe");
                self.pinned_probe = Some(probe);
            }
        }
        let active_probe = self.pinned_probe.or(hover_probe);
        live.refresh(
            diagnostics,
            contexts,
            images,
            active_probe.map(|probe| probe.point.pixel),
            now,
        );
        if let View::Channel(mode) = self.view
            && mode.submission_table()
            && self.show_details
            && live.tiles[0].state.status == Status::Ready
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
        let shared_frame = match self.view {
            View::Compare(_, _) => live.shared_main_eye_frame(),
            _ => None,
        };
        for (index, tile) in live.tiles.iter_mut().enumerate() {
            let rect = viewport.points_for(viewport.tile(tiles, index));
            let title = self.ranges.label(tile.mode).map_or_else(
                || tile.mode.label().to_owned(),
                |range| format!("{} · {range}", tile.mode.label()),
            );
            let mut lines = vec![title];
            if index == 0
                && let Some(frame) = shared_frame
            {
                lines.push(format!("Same MainEye frame {frame}"));
            }
            let probe = active_probe.filter(|probe| probe.point.mode == tile.mode);
            if let Some(probe) = probe.filter(|probe| probe.pinned) {
                let coord = if let Some(source) = probe.producer {
                    format!(
                        "Source texel {}, {} · pinned from frame {}",
                        source.texel[0], source.texel[1], source.source_render_frame
                    )
                } else {
                    let target = probe.point.pixel + viewport.rect.min;
                    format!("Pinned target {}, {}", target.x, target.y)
                };
                lines.push(coord);
            }
            if preview::current_camera(tile.mode) {
                let presented = diagnostics.presented_previews.iter().find(|frame| {
                    frame.generation == live.generation && frame.mode == tile.mode
                });
                if let Some(presented) = presented.filter(|frame| frame.availability.status == Status::Ready) {
                    lines[0].push_str(" · Current MainEye");
                    if let Some(texture) = &tile.direct_texture {
                        painter.image(texture.id(), rect, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)), egui::Color32::WHITE);
                    }
                    if let Some(probe) = probe {
                        if let Some(current) = tile.current.as_ref().filter(|_| tile.state.status == Status::Ready) {
                            let frame = &current.frame;
                            if let Some(plane) = frame.plane(tile.mode) {
                                if frame.frame != presented.frame {
                                    lines.push(format!("Probe sampled MainEye frame {}", frame.frame));
                                }
                                annotate_probe(&mut lines, frame, plane, probe, stream, self.ranges);
                            }
                        } else {
                            lines.push(format!("Probe · {}", status_text(tile.state)));
                        }
                    }
                } else {
                    let state = presented.map_or(tile.state, |frame| frame.availability);
                    lines.push(format!("Live scene · {}", status_text(state)));
                }
            } else if let Some(current) = &tile.current {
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
                if current.slot.is_none() {
                    lines.push(format!("Live scene · {}", status_text(tile.state)));
                } else if frame.is_current_main_eye(plane) {
                    if shared_frame.is_none() {
                        lines[0].push_str(&format!(" · sampled MainEye frame {}", frame.frame));
                    }
                } else if plane.producer.is_none()
                    && let Some(source) = plane.source_frame
                {
                    lines[0].push_str(&format!(" · historical source frame {source}"));
                }
                if let Some(receipt) = plane.producer.filter(|_| current.slot.is_some()) {
                    lines.extend(receipt.title_lines(frame.frame));
                    if tile.mode == Mode::ShadowLod && let Some(report) = &frame.world {
                        let [min, max] = producers::fit(Vec2::new(rect.width(), rect.height()), receipt.size());
                        let region = egui::Rect::from_min_max(
                            rect.min + egui::vec2(min.x, min.y),
                            rect.min + egui::vec2(max.x, max.y),
                        );
                        if let Some(coverage) = report.group_coverage(tile.mode) {
                            lines.extend(coverage.lines());
                        }
                        if let Some(map) = report.map(tile.mode) {
                            let overlay = tile.map_overlay.get_or_insert_with(overlay::Overlay::default);
                            if let Some(callback) = overlay.paint(frame.request, map, region) {
                                painter.with_clip_rect(rect).add(callback);
                            }
                        }
                        if let Some(witness) = report.shadow_witness(receipt) {
                            lines.extend(witness.lines());
                            if let Some(map) = report.shadow_witness_map() {
                                draw_comparison(&painter, rect, region, map, "Caster source bounds");
                            }
                        }
                    }
                    annotate_footer(&painter.with_clip_rect(rect), rect, receipt.legend());
                }
                if tile.mode.spatial()
                    && current.slot.is_some()
                    && let Some(report) = &frame.world
                    && let Some(map) = report.map(tile.mode)
                {
                    if let Some(coverage) = report.group_coverage(tile.mode) {
                        lines.extend(coverage.lines());
                    }
                    let overlay = tile.map_overlay.get_or_insert_with(overlay::Overlay::default);
                    if let Some(callback) = overlay.paint(frame.request, map, rect) {
                        painter.with_clip_rect(rect).add(callback);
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
                            "Hover a group · P pins it · use Instance ID to inspect the visible pixel".to_owned()
                        });
                    }
                }
                if let Some(issue) = plane.terrain_source_availability
                    .filter(|status| status.status != Status::Ready && current.slot.is_some())
                {
                    lines.push(format!("Wilderness terrain · {}", status_text(issue)));
                }
                if current.slot.is_some() {
                    if let Some(key) = plane
                        .geometry
                        .as_ref()
                        .and_then(|receipt| receipt.placement_key())
                    {
                        lines.push(format!("Placement {key}"));
                    } else if let Some(GeometryPlacement::Published { id, .. }) =
                        &frame.selected_placement
                    {
                        lines.push(format!("Placement {id}"));
                    }
                    if let Some(generation) = plane.gi.and_then(|gi| gi.runtime_generation) {
                        lines.push(format!("Bound runtime GI generation {generation}"));
                    }
                    if let Some(probe) = probe {
                        annotate_probe(&mut lines, frame, plane, probe, stream, self.ranges);
                    }
                }
            } else {
                lines.push(format!("Live scene · {}", status_text(tile.state)));
            }
            if let Some(probe) = probe.filter(|probe| probe.pinned) {
                let fraction = (probe.point.pixel.as_vec2() + Vec2::splat(0.5)) / size.as_vec2();
                let point =
                    rect.min + egui::vec2(fraction.x * rect.width(), fraction.y * rect.height());
                let painter = painter.with_clip_rect(rect);
                painter.circle_stroke(point, 5., egui::Stroke::new(3., egui::Color32::BLACK));
                painter.circle_stroke(point, 5., egui::Stroke::new(1.5, egui::Color32::WHITE));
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
                            if let Some(coverage) = report.group_coverage(mode) {
                                for line in coverage.lines() {
                                    ui.label(line);
                                }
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
    for texture in live.scene_textures.into_iter().flatten().chain(live.tiles.into_iter().flat_map(|tile| {
        tile.textures.into_iter().flatten().chain(tile.direct_texture)
    })) {
        contexts.remove_image(texture.image.id());
    }
}

fn add_mark(
    mesh: &mut egui::Mesh,
    map: &spatial::Map,
    mark: spatial::Mark,
    rect: egui::Rect,
    selected: bool,
) {
    for edge in map.edges(mark) {
        add_edge(mesh, edge, mark.class, rect, selected);
    }
}

pub(super) fn add_edge(
    mesh: &mut egui::Mesh,
    edge: [Vec2; 2],
    class: spatial::Class,
    rect: egui::Rect,
    selected: bool,
) {
    let style = class.style();
    let [r, g, b] = style.rgb;
    let color = egui::Color32::from_rgba_unmultiplied(r, g, b, if selected { 255 } else { 205 });
    let size = Vec2::new(rect.width(), rect.height());
    let width = if selected { 3.5 } else { style.width };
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

fn annotate_probe(
    lines: &mut Vec<String>,
    frame: &Frame,
    plane: &Plane,
    probe: EditorProbe,
    stream: &Stream,
    ranges: DisplayRanges,
) {
    let pixel = probe.point.pixel;
    let producer = ProducerProbe::at(frame, plane, pixel);
    if probe.pinned
        && probe
            .producer
            .is_some_and(|anchor| !producer.is_some_and(|actual| anchor.matches(actual)))
    {
        lines.push("Pinned producer changed · clear and pin again".to_owned());
        return;
    }
    if frame
            .preview
            .as_ref()
            .is_none_or(|preview| preview.pixel != Some(pixel))
    {
        lines.push(
            if probe.pinned {
                "Sampling pinned probe…"
            } else {
                "Sampling cursor…"
            }
            .to_owned(),
        );
        return;
    }
    let at = geometry::marker_source(frame, plane, pixel);
    let sample = frame.sample(plane, at);
    let mut value = describe(plane.mode, sample);
    if sample.availability.status == Status::Ready && sample.value.is_some_and(|value| ranges.clamps(plane.mode, value)) {
        value.push_str(" · display clamped");
    }
    if plane.mode.producer_image() {
        if let Some(source) = producer {
            lines.push(format!(
                "Source {}, {} · {value}",
                source.texel[0], source.texel[1]
            ));
        }
    } else {
        let origin = UVec2::from_array(frame.camera.viewport_origin);
        let target = pixel + origin;
        let coordinate = match plane.mode.has_main_pass_sample()
            .then(|| geometry::raster_pixel(frame, at))
            .flatten()
            .filter(|&raster| raster != target)
        {
            Some(raster) => format!(
                "Target {}, {} · raster {}, {}",
                target.x, target.y, raster.x, raster.y
            ),
            None => format!("Target {}, {}", target.x, target.y),
        };
        lines.push(format!("{coordinate} · {value}"));
        if !preview::selected_points(plane.mode)
            && let Some(key) = frame.placement_key(stream, at)
        {
            lines.push(format!("Visible main surface {key}"));
        }
    }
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
        Some(Value::Reflection(sample)) => {
            let [r, g, b] = sample.rgb;
            let source = if mode == Mode::ReflectionLod { "mirror" } else { "SSR donor" };
            format!("{source} depth {:.2} m · linear RGB {r:.3}, {g:.3}, {b:.3}", sample.depth_m)
        }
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
    let source = match sample.source {
        Some("terrain") => Some("Terrain"),
        Some("streamed_terrain_material") => Some("Wilderness material"),
        Some("streamed_terrain_depth") => Some("Wilderness depth"),
        Some("deferred_surface_depth") => Some("Deferred surface depth"),
        Some("deferred_pbr") => Some("Deferred PBR"),
        Some("standard_material") => Some("StandardMaterial"),
        Some("streamed_terrain") => Some("Wilderness"),
        Some("procedural_grass") => Some("Procedural grass"),
        Some("aggregate_replay_layers") => Some("aggregate · no single owner"),
        _ => None,
    };
    if sample.availability.status == Status::Ready {
        [Some(value.as_str()), source, sample.availability.reason].into_iter().flatten().collect::<Vec<_>>().join(" · ")
    } else {
        [Some(sample.availability.status.label()), Some(value.as_str()), sample.availability.reason]
            .into_iter().flatten().collect::<Vec<_>>().join(" · ")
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
        let viewport = test_viewport(UVec2::new(1000, 750), 1.);
        let tile = viewport.tile(4, 3);
        assert_eq!(viewport.sample(tile, viewport.points_for(tile).center()), Some(UVec2::new(500, 374)));
        assert_eq!(viewport.sample(tile, viewport.points_for(tile).max), None);
        assert_eq!(viewport.sample(tile, viewport.points().min), None);
    }

    #[test]
    fn comparison_samples_the_display_cell_at_fractional_dpi() {
        let size = UVec2::new(1051, 811);
        for scale in [1.0, 1.25, 1.5, 1.75] {
            let viewport = test_viewport(size, scale);
            let tile = viewport.tile(4, 1);
            assert_eq!(tile.size(), UVec2::new(526, 405));
            for cell in [UVec2::ZERO, UVec2::new(300, 312), tile.size() - UVec2::ONE] {
                let physical = (tile.min + cell).as_vec2() + Vec2::splat(0.25);
                let point = egui::pos2(physical.x / scale, physical.y / scale);
                let source = |out, full, display| ((2 * out + 1) * full - 1) / (2 * display);
                let expected = UVec2::new(source(cell.x, size.x, tile.width()), source(cell.y, size.y, tile.height()));
                assert_eq!(viewport.sample(tile, point), Some(expected));
            }
        }
    }

    fn test_viewport(size: UVec2, scale: f32) -> preview::Viewport {
        let origin = UVec2::new(14, 53);
        preview::Viewport { eye: Entity::PLACEHOLDER, target: origin + size, rect: URect::from_corners(origin, origin + size), scale: scale.to_bits() }
    }

}

#[cfg(test)]
mod request_tests {
    use super::*;

    fn live(now: Instant) -> LiveView {
        let viewport = preview::Viewport {
            eye: Entity::from_raw_u32(1).unwrap(),
            target: UVec2::new(700, 500),
            rect: URect::from_corners(UVec2::new(0, 70), UVec2::new(450, 500)),
            scale: 1.25_f32.to_bits(),
        };
        let mut final_tile = Tile::new(Mode::Ao);
        final_tile.textures = Some(std::array::from_fn(preview::Texture::test));
        let mut depth = Tile::new(Mode::BaseColor);
        depth.textures = Some(std::array::from_fn(|slot| preview::Texture::test(2 + slot)));
        LiveView {
            selection: Selection {
                view: View::Compare("Frame", &Mode::DEFAULT),
                ranges: DisplayRanges::default(),
                viewport,
                space: "observatory".to_owned(),
                placement: None,
                shadow: None,
            },
            generation: 3,
            tiles: vec![final_tile, depth],
            in_flight: None,
            next_refresh: now,
            scene_textures: None,
            scene_slot: None,
        }
    }

    fn request(
        live: &mut LiveView,
        diagnostics: &mut Diagnostics,
        modes: &[Mode],
        now: Instant,
    ) -> Frame {
        let viewport = live.selection.viewport;
        let request = preview::Request {
            generation: live.generation,
            viewport,
            ranges: DisplayRanges::default(),
            pixel: None,
            shadow: None,
            outputs: live
                .tiles
                .iter()
                .filter(|tile| modes.contains(&tile.mode))
                .filter_map(|tile| {
                    Some((tile.mode, tile.textures.as_ref()?[tile.next_slot()].target()))
                })
                .collect(),
        };
        let id = diagnostics.submit_preview(modes.to_vec(), request.clone());
        live.in_flight = Some(RequestInFlight {
            id,
            modes: modes.to_vec(),
            expires: now + TIMEOUT,
        });
        let render_frame = id as u32 + 100;
        Frame {
            request: id,
            frame: render_frame,
            camera: CameraAtFrame {
                name: "MainEye",
                entity: viewport.eye.to_bits(),
                space: live.selection.space.clone(),
                world_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                clip_from_view: Mat4::IDENTITY.to_cols_array_2d(),
                target_size: viewport.target.to_array(),
                viewport_origin: viewport.rect.min.to_array(),
                viewport_size: viewport.rect.size().to_array(),
                main_pass_size: viewport.rect.size().to_array(),
                exposure: 1.,
            },
            placement: None,
            selected_placement: live.selection.placement.clone(),
            planes: modes
                .iter()
                .map(|&mode| Plane {
                    mode,
                    availability: Availability::READY,
                    source_frame: Some(render_frame),
                    gi: None,
                    terrain_source_availability: None,
                    geometry: None,
                    producer: None,
                    words: Vec::new(),
                })
                .collect(),
            timing: None,
            world: None,
            preview: Some(request),
        }
    }

    #[test]
    fn acknowledged_pending_cannot_exhaust_transport_and_recovers_by_itself() {
        let mut now = Instant::now();
        let mut diagnostics = Diagnostics::test();
        let mut live = live(now);
        for _ in 0..(ATTEMPTS + 2) {
            assert!(live.tiles[0].can_refresh(now));
            let mut frame = request(&mut live, &mut diagnostics, &[Mode::Ao], now);
            frame.planes[0].availability = Availability::pending("waiting for the source");
            frame.planes[0].source_frame = None;
            diagnostics.preview_frame = Some(frame);
            live.poll(&mut diagnostics, now);
            assert!(live.in_flight.is_none());
            assert_eq!(live.tiles[0].attempts, 0);
            assert_eq!(live.tiles[0].state.status, Status::Pending);
            assert!(!live.tiles[0].can_refresh(now + REFRESH));
            assert!(live.tiles[0].displayed().is_none());
            now += AVAILABILITY_REFRESH;
        }
        let ready = request(&mut live, &mut diagnostics, &[Mode::Ao], now);
        let frame = ready.frame;
        diagnostics.preview_frame = Some(ready);
        live.poll(&mut diagnostics, now);
        assert_eq!(live.tiles[0].displayed().unwrap().frame, frame);
    }

    #[test]
    fn ordinary_tiles_evict_explicit_unavailability_in_compare_and_recover() {
        let mut now = Instant::now();
        let mut diagnostics = Diagnostics::test();
        let mut live = live(now);
        let modes = [Mode::Ao, Mode::BaseColor];
        let first = request(&mut live, &mut diagnostics, &modes, now);
        let first_frame = first.frame;
        diagnostics.preview_frame = Some(first);
        live.poll(&mut diagnostics, now);
        assert_eq!(live.shared_main_eye_frame(), Some(first_frame));
        for status in [Status::Disabled, Status::Unsupported] {
            let mut unavailable = request(&mut live, &mut diagnostics, &modes, now);
            unavailable.planes[0].availability = Availability::new(status, Some("source reason"));
            unavailable.planes[0].source_frame = None;
            // Keep the valid image while a possible replacement is genuinely in flight.
            live.poll(&mut diagnostics, now);
            assert!(live.tiles[0].displayed().is_some());
            diagnostics.preview_frame = Some(unavailable);
            live.poll(&mut diagnostics, now);
            assert!(live.tiles[0].displayed().is_none());
            assert_eq!(live.tiles[0].state.status, status);
            assert!(!live.tiles[0].can_refresh(now + REFRESH));
            assert!(live.tiles[1].displayed().is_some());
            assert_eq!(live.shared_main_eye_frame(), None);
            now += AVAILABILITY_REFRESH;
            let newer = request(&mut live, &mut diagnostics, &[Mode::Ao], now);
            let newer_frame = newer.frame;
            diagnostics.preview_frame = Some(newer);
            live.poll(&mut diagnostics, now);
            assert_eq!(live.tiles[0].displayed().unwrap().frame, newer_frame);
            assert_eq!(live.shared_main_eye_frame(), None);
        }
        let mut historical = request(&mut live, &mut diagnostics, &modes, now);
        historical.planes[0].source_frame = Some(historical.frame - 1);
        diagnostics.preview_frame = Some(historical);
        live.poll(&mut diagnostics, now);
        assert!(live.tiles[0].displayed().is_some());
        assert_eq!(live.shared_main_eye_frame(), None);
    }

    #[test]
    fn response_from_an_older_request_never_paints_the_new_request() {
        let now = Instant::now();
        let mut diagnostics = Diagnostics::test();
        let mut live = live(now);
        let older = request(&mut live, &mut diagnostics, &[Mode::Ao], now);
        diagnostics.cancel_preview();
        let newer = request(&mut live, &mut diagnostics, &[Mode::Ao], now);
        diagnostics.preview_frame = Some(older);
        live.poll(&mut diagnostics, now);
        assert!(live.in_flight.is_some());
        assert!(live.tiles[0].displayed().is_none());

        let expected = newer.frame;
        diagnostics.preview_frame = Some(newer);
        live.poll(&mut diagnostics, now);
        assert_eq!(live.tiles[0].displayed().unwrap().frame, expected);
    }

    #[test]
    fn lost_or_mismatched_response_requires_manual_retry_and_only_affects_its_tile() {
        let mut now = Instant::now();
        let mut diagnostics = Diagnostics::test();
        let mut live = live(now);
        for attempt in 0..ATTEMPTS {
            let mut frame = request(&mut live, &mut diagnostics, &[Mode::Ao], now);
            match attempt {
                0 => frame.camera.viewport_origin[0] += 1,
                1 => frame.preview.as_mut().unwrap().generation += 1,
                2 => frame.camera.space = "other room".to_owned(),
                _ => frame.camera.entity = Entity::from_raw_u32(2).unwrap().to_bits(),
            }
            if attempt != ATTEMPTS - 1 {
                diagnostics.preview_frame = Some(frame);
            }
            live.poll(&mut diagnostics, now + TIMEOUT / 2);
            assert!(live.in_flight.is_some() && live.tiles[0].displayed().is_none());
            now += TIMEOUT;
            live.poll(&mut diagnostics, now);
            assert!(live.in_flight.is_none() && diagnostics.preview_request.is_none());
            now += REFRESH;
        }
        assert!(!live.tiles[0].can_refresh(now));
        assert_eq!(live.tiles[0].state.status, Status::Failed);
        assert!(live.tiles[0].state.reason.unwrap().contains("in time"));
        assert!(live.tiles[1].can_refresh(now));

        live.tiles[0].retry_manually();
        assert!(live.tiles[0].can_refresh(now));
        let mut frame = request(&mut live, &mut diagnostics, &[Mode::Ao], now);
        frame.preview.as_mut().unwrap().outputs.clear();
        diagnostics.preview_frame = Some(frame);
        live.poll(&mut diagnostics, now);
        assert!(live.tiles[0].displayed().is_none());
        assert!(live.tiles[0].state.reason.unwrap().contains("bind"));

        let frame = request(&mut live, &mut diagnostics, &[Mode::Ao], now);
        diagnostics.preview_frame = Some(frame);
        live.poll(&mut diagnostics, now);
        assert!(live.tiles[0].displayed().is_some());

        let _ = request(&mut live, &mut diagnostics, &[Mode::BaseColor], now);
        let save_id = diagnostics.submit(vec![Mode::Ao], None);
        diagnostics.cancel_preview();
        assert_eq!(diagnostics.next_request().unwrap().id, save_id);
    }

    #[test]
    fn current_camera_probe_retries_then_recovers_without_a_retained_texture() {
        let mut now = Instant::now();
        let mut diagnostics = Diagnostics::test();
        let mut live = live(now);
        live.tiles = vec![Tile::new(Mode::Id)];
        let pending = request(&mut live, &mut diagnostics, &[Mode::Id], now);
        diagnostics.preview_frame = Some(pending);
        live.poll(&mut diagnostics, now);
        assert_eq!(live.tiles[0].state.status, Status::Ready);
        assert!(live.tiles[0].current.is_some());
        assert!(live.shared_main_eye_frame().is_none());

        for attempt in 1..=ATTEMPTS {
            let _lost = request(&mut live, &mut diagnostics, &[Mode::Id], now);
            now += TIMEOUT;
            live.poll(&mut diagnostics, now);
            assert_eq!(live.tiles[0].attempts, attempt);
            assert!(live.tiles[0].current.is_none(), "a lost probe cannot display an older value");
            now += REFRESH;
        }
        assert_eq!(live.tiles[0].state.status, Status::Failed);
        assert!(live.tiles[0].state.reason.unwrap().contains("probe request"));
        assert!(!live.tiles[0].can_refresh(now));
        live.tiles[0].retry_manually();
        assert!(live.tiles[0].can_refresh(now));
        let ready = request(&mut live, &mut diagnostics, &[Mode::Id], now);
        diagnostics.preview_frame = Some(ready);
        live.poll(&mut diagnostics, now);
        assert_eq!(live.tiles[0].state.status, Status::Ready);
        assert!(live.tiles[0].current.is_some());
        assert!(live.tiles[0].displayed().is_none(), "the probe does not set the compositor image source");
    }

    #[test]
    fn unavailable_spatial_tile_releases_shared_image_but_keeps_report_frame() {
        let now = Instant::now();
        let mut live = live(now);
        let mut diagnostics = Diagnostics::test();
        let frame = |live: &mut LiveView, diagnostics: &mut Diagnostics| {
            Arc::new(request(live, diagnostics, &[Mode::Ao], now))
        };
        let mut main = Tile::new(Mode::MainLod);
        let mut terrain = Tile::new(Mode::TerrainResidency);
        for tile in [&mut main, &mut terrain] {
            tile.present(
                &frame(&mut live, &mut diagnostics),
                Availability::READY,
                Some(0),
                now,
            );
            assert_eq!(tile.current.as_ref().unwrap().slot, Some(0));
        }

        for (slot, status) in [(1, Status::Disabled), (0, Status::Pending)] {
            let frame = frame(&mut live, &mut diagnostics);
            main.present(&frame, Availability::READY, Some(slot), now);
            terrain.present(&frame, Availability::new(status, None), Some(slot), now);
            assert_eq!(main.current.as_ref().unwrap().slot, Some(slot));
            let unavailable = terrain.current.as_ref().unwrap();
            assert_eq!(unavailable.slot, None);
            assert!(Arc::ptr_eq(&unavailable.frame, &frame));
        }
    }
}
