use super::forest_projection::{
    ForestProjectionCache, ForestProjectionPass, ForestProjectionVisits, ForestResidualProjection,
    receipts, scoped::ScopedForestProjection,
};
use super::forest_source::{ForestPageResidual, ForestSourcePartition};
use super::{PlacementDraws, PlacementIndex, Stream};
use crate::{
    Pilot,
    render::Surface,
    texture::{TextureRefinementSources, TextureStream, TextureView},
    transform,
};
use bevy::diagnostic::FrameCount;
use bevy::prelude::*;
use mundus_world::PlacementPageId;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

mod samples;
use samples::DemandSamples;

/// Draw section changes since the last demand update, by room generation.
#[derive(Default)]
pub(super) struct PageChanges {
    rooms: HashMap<Entity, BTreeSet<PlacementPageId>>,
    revisions: u64,
}

impl PageChanges {
    pub(super) fn section_changed(&mut self, room: Entity, id: PlacementPageId) {
        self.rooms.entry(room).or_default().insert(id);
    }

    fn clear(&mut self) {
        self.rooms.clear();
        self.revisions = 0;
    }
}

impl Stream {
    pub(super) fn placement_demand_page_changed(&mut self, room: Entity, id: PlacementPageId) {
        self.placement_revision += 1;
        self.placement_demand_changes.revisions += 1;
        self.placement_demand_changes.section_changed(room, id);
    }
}

#[derive(Clone)]
pub(super) enum ForestDemandCut {
    Legacy(ForestResidualProjection),
    Scoped(Arc<ScopedForestProjection>),
}

impl ForestDemandCut {
    fn for_current(self, stream: &Stream, space: &str) -> Option<Self> {
        match self {
            Self::Legacy(cut) => cut.applies(stream).then_some(Self::Legacy(cut)),
            Self::Scoped(view) => view.for_current(stream, space).map(Self::Scoped),
        }
    }

    fn same_coverage(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Legacy(a), Self::Legacy(b)) => a.same_coverage(b),
            (Self::Scoped(a), Self::Scoped(b)) => a.same_coverage(b),
            _ => false,
        }
    }

    fn page_partition(&self, id: PlacementPageId) -> Option<&ForestSourcePartition> {
        match self {
            Self::Legacy(cut) => Some(cut.partition()),
            Self::Scoped(view) => view.page_partition(id),
        }
    }

    pub(super) fn page(&self, id: PlacementPageId, root: Entity) -> Option<&ForestPageResidual> {
        self.page_partition(id)?.page_at(id, root)
    }

    pub(super) fn page_binding(
        &self,
        id: PlacementPageId,
        root: Entity,
    ) -> Option<(&ForestPageResidual, &Arc<()>)> {
        let partition = self.page_partition(id)?;
        Some((partition.page_at(id, root)?, partition.generation()))
    }

    fn projected_pages(&self, mut add: impl FnMut(PlacementPageId)) {
        match self {
            Self::Legacy(cut) => cut.partition().projected_pages().for_each(add),
            Self::Scoped(view) => view.projected_pages().for_each(&mut add),
        }
    }

    pub(super) fn projected_changes(
        previous: Option<&Self>,
        next: Option<&Self>,
        mut add: impl FnMut(PlacementPageId),
    ) {
        match (previous, next) {
            (Some(Self::Scoped(previous)), Some(Self::Scoped(next))) => {
                next.projected_changes(previous, add);
            }
            (Some(previous), Some(next)) if previous.same_coverage(next) => {}
            _ => {
                for cut in previous.into_iter().chain(next) {
                    cut.projected_pages(&mut add);
                }
            }
        }
    }

    fn cpu_receipt(
        &self,
        id: mundus_world::PlacementPageId,
        camera: Option<Entity>,
    ) -> Option<receipts::Applied> {
        match self {
            Self::Legacy(cut) => cut.cpu_receipt(camera),
            Self::Scoped(view) => view.cpu_receipt(id),
        }
    }

    fn for_each_coarse_mesh(&self, add: impl FnMut(usize)) {
        match self {
            Self::Legacy(cut) => cut.coarse_meshes().for_each(add),
            Self::Scoped(view) => view.coarse_meshes().for_each(add),
        }
    }
}

/// One high-water mark per view. Mesh presence at zero pixels pins the room's coarse tier.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ViewPixels {
    pub main: Option<u32>,
    pub portal: Option<u32>,
    reflected: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum DemandView {
    Main,
    Portal,
    Reflected,
}

impl ViewPixels {
    #[cfg(test)]
    pub(crate) fn test_channels(
        main: Option<u32>,
        portal: Option<u32>,
        reflected: Option<u32>,
    ) -> Self {
        Self {
            main,
            portal,
            reflected,
        }
    }

    /// Reflection still shares the room's physical allocations and priority.
    pub(crate) fn main_room(&self) -> Option<u32> {
        self.main.max(self.reflected)
    }

    fn get(&self, view: DemandView) -> u32 {
        match view {
            DemandView::Main => self.main,
            DemandView::Portal => self.portal,
            DemandView::Reflected => self.reflected,
        }
        .unwrap_or_default()
    }

    fn add(&mut self, view: DemandView, pixels: u32) {
        let field = match view {
            DemandView::Main => &mut self.main,
            DemandView::Portal => &mut self.portal,
            DemandView::Reflected => &mut self.reflected,
        };
        *field = Some(field.unwrap_or_default().max(pixels));
    }
}

#[derive(Resource, Default)]
pub(crate) struct PlacementDemand {
    pub textures: HashMap<usize, ViewPixels>,
    pub meshes: HashMap<usize, ViewPixels>,
    pub spatial_meshes: HashSet<usize>,
    previous: DemandInputs,
    forest: [Option<ForestDemandCut>; 2],
    scoped_pages: BTreeSet<PlacementPageId>,
    uncut: Option<UncutDemand>,
    samples: Option<DemandSamples>,
    texture_refinement_sources: Option<TextureRefinementSources>,
    texture_refinements: Arc<BTreeMap<usize, u32>>,
    last_eye_change: Option<u32>,
    continuous_motion: bool,
    pub(super) visits: ForestProjectionVisits,
    pub(super) application_frame: u32,
    trace_eyes: [Option<Entity>; 2],
    // Shared Mesh3d bindings and stock reflected nominations retain their
    // original projection during a mirror-color cut-only transition.
    pub(crate) revision: u64,
    pub(crate) aggregate_revision: u64,
    // Only present when the latest aggregate revision is a sampled delta.
    sampled_changes: Option<SampledDemandChanges>,
    pub(super) binding_view_revision: u64,
    pub(super) main_revision: u64,
    main_volume: Option<crate::texture::CullingVolume>,
    mirror_volume: Option<crate::texture::CullingVolume>,
    portal_volume: Option<crate::texture::CullingVolume>,
}

#[derive(Default)]
struct SampledDemandChanges {
    meshes: Vec<usize>,
    textures: Vec<usize>,
}

// A stable view's demand outside pages whose coverage can change. Keep those
// pages as a separate input to the maximum, including when a cut is withdrawn.
struct UncutDemand {
    textures: HashMap<usize, ViewPixels>,
    meshes: HashMap<usize, ViewPixels>,
    spatial_meshes: HashSet<usize>,
}

#[derive(Default)]
struct DemandInputs {
    placement_revision: u64,
    main_space: String,
    main: Option<TextureView>,
    mirror: Option<TextureView>,
    portal_space: String,
    portal: Option<TextureView>,
    active: bool,
}

struct DemandViews<'a> {
    main_space: &'a str,
    main: &'a TextureView,
    portal: Option<(&'a str, &'a TextureView)>,
    active: bool,
    mirror: Option<&'a TextureView>,
    forest: &'a [Option<ForestDemandCut>; 2],
}

impl DemandInputs {
    fn set(
        &mut self,
        placement_revision: u64,
        main_space: &str,
        main: &TextureView,
        portal: Option<(&str, &TextureView)>,
        active: bool,
        mirror: Option<&TextureView>,
    ) {
        let (portal_space, portal_view) = portal.unzip();
        let portal_space = portal_space.unwrap_or_default();
        self.placement_revision = placement_revision;
        self.active = active;
        main_space.clone_into(&mut self.main_space);
        portal_space.clone_into(&mut self.portal_space);
        self.main = Some(main.clone());
        self.mirror = mirror.cloned();
        self.portal = portal_view.cloned();
    }
}

impl PlacementDemand {
    fn sampled_changes_since(&self, previous: u64) -> Option<&SampledDemandChanges> {
        if previous.checked_add(1) == Some(self.aggregate_revision) {
            self.sampled_changes.as_ref()
        } else {
            None
        }
    }

    pub(crate) fn mesh_changes_since(&self, previous: Option<u64>) -> Option<&[usize]> {
        Some(&self.sampled_changes_since(previous?)?.meshes)
    }

    pub(crate) fn texture_source_changes_since(
        &self,
        previous: u64,
    ) -> Option<(&[usize], &[usize])> {
        let changes = self.sampled_changes_since(previous)?;
        Some((&changes.textures, &changes.meshes))
    }

    pub(super) fn trace_footprint_enabled(&self) -> bool {
        self.trace_eyes[ForestProjectionPass::Main.index()].is_some()
    }

    pub(crate) fn footprint_update_frame(&self) -> Option<u32> {
        self.trace_footprint_enabled()
            .then_some(self.application_frame)
    }

    pub(super) fn trace_page(
        &self,
        pass: ForestProjectionPass,
        id: mundus_world::PlacementPageId,
        page_root: Entity,
        cut: Option<&ForestDemandCut>,
    ) -> Option<receipts::Page> {
        if !self.trace_footprint_enabled() {
            return None;
        }
        let camera = self.trace_eyes[pass.index()];
        receipts::Page::new(
            self.application_frame,
            self.revision,
            pass,
            camera,
            id,
            page_root,
            || cut?.cpu_receipt(id, camera),
        )
    }

    pub(super) fn forest(&self, pass: ForestProjectionPass) -> Option<&ForestResidualProjection> {
        match self.forest[pass.index()].as_ref()? {
            ForestDemandCut::Legacy(cut) => Some(cut),
            ForestDemandCut::Scoped(_) => None,
        }
    }

    pub(super) fn forest_for_binding(
        &self,
        pass: ForestProjectionPass,
        stream: &Stream,
    ) -> Option<ForestDemandCut> {
        self.forest[pass.index()]
            .clone()?
            .for_current(stream, &self.previous.main_space)
    }

    pub(crate) fn forest_texture_pixels<'a>(
        &'a self,
        pass: ForestProjectionPass,
        cache: Option<&'a ForestProjectionCache>,
    ) -> Option<&'a Arc<BTreeMap<usize, u32>>> {
        match self.forest[pass.index()].as_ref() {
            Some(ForestDemandCut::Scoped(view)) => Some(view.retained_texture_pixels()),
            _ => cache?.retained_texture_pixels(pass),
        }
    }

    pub(super) fn binding_space(&self) -> &str {
        &self.previous.main_space
    }

    pub(super) fn is_main_space(&self, space: &str) -> bool {
        self.previous.main.is_some() && self.previous.main_space == space
    }

    pub(super) fn main_eye_position(&self) -> Option<bevy::math::DVec3> {
        self.main_volume
            .as_ref()
            .map(crate::texture::CullingVolume::eye_position)
    }

    pub(super) fn binding_views(&self) -> Option<(&TextureView, Option<&TextureView>)> {
        if self.previous.portal.is_some()
            || self.main_volume.is_none()
            || (self.previous.mirror.is_some() && self.mirror_volume.is_none())
        {
            return None;
        }
        Some((self.previous.main.as_ref()?, self.previous.mirror.as_ref()))
    }

    pub(super) fn uses_motion_binding(&self) -> bool {
        self.samples.is_some()
            && self.continuous_motion
            && self
                .last_eye_change
                .is_some_and(|frame| self.application_frame.wrapping_sub(frame) <= 2)
    }

    pub(crate) fn uses_radial_demand(&self) -> bool {
        self.samples.is_some()
    }

    #[cfg(test)]
    pub(super) fn sampled_visits(&self) -> usize {
        self.samples.as_ref().unwrap().last_visited
    }

    pub(crate) fn texture_refinements(&self) -> Option<&Arc<BTreeMap<usize, u32>>> {
        self.samples.as_ref().map(|_| &self.texture_refinements)
    }

    pub(super) fn outside_binding_views(&self, bounds: [Vec3; 2], motion: (f64, f64)) -> bool {
        [&self.main_volume, &self.mirror_volume]
            .into_iter()
            .flatten()
            .all(|volume| {
                volume
                    .swept_footprint(bounds, 1.0, Vec3::ONE, motion.0, motion.1)
                    .1
                    == 0
            })
    }

    pub(super) fn uses_secondary_geometry(&self, space: &str, shadows: bool) -> bool {
        shadows
            || (self.previous.main_space == space && self.previous.mirror.is_some())
            || (self.previous.active
                && self.previous.portal_space == space
                && self
                    .previous
                    .portal
                    .as_ref()
                    .is_some_and(|view| !view.prefetch))
    }

    pub(super) fn draw_pixels(
        &self,
        space: &str,
        shadows: bool,
        motion: (f64, f64),
    ) -> impl Fn(&super::SpatialDraw, Option<(bool, u32)>) -> (bool, u32) + '_ {
        let main = (self.previous.main.is_some() && self.previous.main_space == space)
            .then_some(self.main_volume.as_ref());
        let mirror = (self.previous.main_space == space && self.previous.mirror.is_some())
            .then_some(self.mirror_volume.as_ref());
        let portal = (self.previous.active
            && self.previous.portal_space == space
            && self
                .previous
                .portal
                .as_ref()
                .is_some_and(|view| !view.prefetch))
        .then_some(self.portal_volume.as_ref());
        move |draw, main_pixels| {
            let project = |volume: Option<&crate::texture::CullingVolume>| {
                volume.map_or((true, u32::MAX), |v| {
                    if motion == (0.0, 0.0) {
                        let (color, combined) =
                            v.draw_pixels(draw.bounds, draw.widths, draw.diameter, shadows);
                        return (color != 0, combined);
                    }
                    let (visible, color) =
                        moving_footprint(v, draw.bounds, draw.widths, draw.diameter, motion);
                    let combined = if shadows {
                        v.shadow_floor_with_motion(draw.bounds, draw.diameter, color, motion.0)
                    } else {
                        color
                    };
                    (visible, combined)
                })
            };
            let main = main.map(|volume| match (volume, main_pixels) {
                (Some(volume), Some((visible, color))) if shadows => (
                    visible,
                    volume.shadow_floor_with_motion(draw.bounds, draw.diameter, color, motion.0),
                ),
                (_, Some(footprint)) => footprint,
                (_, None) => project(volume),
            });
            [portal, mirror]
                .into_iter()
                .flatten()
                .map(project)
                .chain(main)
                .fold((false, 0), |(visible, pixels), (in_crop, combined)| {
                    (visible || in_crop, pixels.max(combined))
                })
        }
    }

    #[cfg(test)]
    fn main_draw_pixels(&self, draw: &super::SpatialDraw) -> u32 {
        self.main_footprint(draw.bounds, draw.widths, draw.diameter, (0.0, 0.0))
            .1
    }

    pub(super) fn main_footprint(
        &self,
        bounds: [Vec3; 2],
        widths: Vec3,
        diameter: f64,
        motion: (f64, f64),
    ) -> (bool, u32) {
        self.main_volume
            .as_ref()
            .map_or((true, u32::MAX), |volume| {
                moving_footprint(volume, bounds, widths, diameter, motion)
            })
    }

    pub(super) fn main_color_radial_demand(&self) -> Option<crate::texture::RadialDemand> {
        if self.previous.active || self.previous.mirror.is_some() {
            return None;
        }
        self.main_volume
            .as_ref()
            .map(crate::texture::CullingVolume::radial_demand)
    }

    pub(crate) fn evaluated_for(&self, stream: &Stream, space: &str) -> bool {
        self.previous.main.is_some()
            && self.previous.main_space == space
            && self.previous.placement_revision == stream.placement_revision
            && stream.resident.contains_key(space)
    }

    fn project(
        &mut self,
        index: &PlacementIndex,
        view: &TextureView,
        owner: DemandView,
        meshes: bool,
    ) -> usize {
        let trace = self.trace_footprint_enabled() || trace_forest_visits();
        let mut visits = 0;
        let volume = view.culling_volume();
        for group in &index.groups {
            let mesh = group.mesh.filter(|_| meshes);
            let texture_floor = group
                .textures
                .iter()
                .map(|(_, slot)| self.textures.get(&slot).map_or(0, |p| p.get(owner)))
                .min();
            let mesh_floor = mesh.map(|s| self.meshes.get(&s).map_or(0, |p| p.get(owner)));
            let Some(floor) = texture_floor.into_iter().chain(mesh_floor).min() else {
                continue;
            };
            let pixels = index.maximum(group, volume.as_ref(), floor, |bounds| {
                visits += usize::from(trace);
                view.pixels(bounds)
            });
            if pixels == floor {
                continue;
            }
            for (_, slot) in group.textures.iter() {
                self.textures.entry(slot).or_default().add(owner, pixels);
            }
            if let Some(slot) = mesh {
                self.meshes.entry(slot).or_default().add(owner, pixels);
            }
        }
        visits
    }

    #[cfg(test)]
    pub(super) fn collect(
        &mut self,
        stream: &Stream,
        main_space: &str,
        main: &TextureView,
        portal: Option<(&str, &TextureView)>,
        active: bool,
        mirror: Option<&TextureView>,
    ) -> bool {
        self.collect_scoped(stream, main_space, main, portal, active, mirror, [None; 2])
    }

    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "the existing views and their independently owned forest cuts"
    )]
    pub(super) fn collect_scoped(
        &mut self,
        stream: &Stream,
        main_space: &str,
        main: &TextureView,
        portal: Option<(&str, &TextureView)>,
        active: bool,
        mirror: Option<&TextureView>,
        forest: [Option<&ForestResidualProjection>; 2],
    ) -> bool {
        self.collect_projected(
            stream,
            main_space,
            main,
            portal,
            active,
            mirror,
            forest.map(|cut| cut.cloned().map(ForestDemandCut::Legacy)),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the existing views and their forest cut snapshots"
    )]
    fn collect_projected(
        &mut self,
        stream: &Stream,
        main_space: &str,
        main: &TextureView,
        portal: Option<(&str, &TextureView)>,
        active: bool,
        mirror: Option<&TextureView>,
        forest: [Option<ForestDemandCut>; 2],
    ) -> bool {
        self.visits = ForestProjectionVisits::default();
        let [main_forest, reflected_forest] =
            forest.map(|cut| cut.and_then(|cut| cut.for_current(stream, main_space)));
        let reflected_forest = reflected_forest.filter(|_| mirror.is_some());
        let forest = [main_forest, reflected_forest];
        let [main_cut_changed, reflected_cut_changed] = ForestProjectionPass::ALL.map(|pass| {
            let index = pass.index();
            match (self.forest[index].as_ref(), forest[index].as_ref()) {
                (None, None) => false,
                (Some(old), Some(new)) => !old.same_coverage(new),
                _ => true,
            }
        });
        let main_changed =
            self.previous.main_space != main_space || self.previous.main.as_ref() != Some(main);
        let placement_updates = stream
            .placement_revision
            .wrapping_sub(self.previous.placement_revision);
        let mirror_changed = self.previous.mirror.as_ref() != mirror;
        let portal_changed = self.previous.active != active
            || portal
                != self
                    .previous
                    .portal
                    .as_ref()
                    .map(|view| (self.previous.portal_space.as_str(), view));
        let views_changed = main_changed || mirror_changed || portal_changed;
        let positions_changed = self.previous.main_space != main_space
            || self
                .previous
                .main
                .as_ref()
                .is_none_or(|old| !main.same_position_projection(old))
            || match (self.previous.mirror.as_ref(), mirror) {
                (Some(old), Some(new)) => !new.same_position_projection(old),
                (None, None) => false,
                _ => true,
            };
        let inputs_changed = views_changed || placement_updates != 0;
        if main_changed || mirror_changed {
            let recent = self
                .last_eye_change
                .replace(self.application_frame)
                .is_some_and(|frame| (1..=2).contains(&self.application_frame.wrapping_sub(frame)));
            let continuous = |view: &TextureView, previous: Option<&TextureView>| {
                previous
                    .and_then(|previous| view.motion_from(previous))
                    .is_some_and(|(_, chord)| chord <= 0.13)
            };
            self.continuous_motion = recent
                && (!main_changed || continuous(main, self.previous.main.as_ref()))
                && (!mirror_changed
                    || mirror.is_some_and(|view| continuous(view, self.previous.mirror.as_ref())));
        }
        // Request exact startup coverage before preparing the surrounding
        // area. The ordinary page set then needs a fresh estimate on position,
        // projection, source or coverage changes, independently of heading.
        let sampled_room = stream.resident.get(main_space).filter(|room| {
            stream.static_mesh_batch_spatial_lod
                && !self.trace_footprint_enabled()
                && portal.is_none()
                && stream.resident.len() == 1
                && room
                    .pages
                    .as_ref()
                    .is_some_and(|pages| pages.main_ready_once)
        });
        if views_changed && stream.static_mesh_batch_spatial_lod {
            self.main_volume = main.culling_volume();
            self.mirror_volume = mirror.and_then(TextureView::culling_volume);
            self.portal_volume = portal.and_then(|(_, view)| view.culling_volume());
        }
        let samples_available = sampled_room.is_some()
            && self.main_volume.is_some()
            && (mirror.is_none() || self.mirror_volume.is_some());
        let sampled_owner = sampled_room
            .filter(|_| samples_available)
            .map(|room| room.root);
        let sample_scope_changed = sampled_owner != self.samples.as_ref().map(DemandSamples::room);
        let page_changes =
            sampled_room.and_then(|room| stream.placement_demand_changes.rooms.get(&room.root));
        if !inputs_changed
            && !main_cut_changed
            && !reflected_cut_changed
            && !sample_scope_changed
            && (!samples_available || page_changes.is_none())
        {
            // Physical submission and standby receipts can refresh independently.
            self.forest = forest;
            return false;
        }
        if inputs_changed {
            self.previous.set(
                stream.placement_revision,
                main_space,
                main,
                portal,
                active,
                mirror,
            );
        }
        self.revision += u64::from(inputs_changed || main_cut_changed);
        self.main_revision += u64::from(main_changed);
        let additions = &stream.placement_demand_additions;
        let destructive_change =
            placement_updates != 0 && placement_updates != additions.len() as u64;
        if views_changed || destructive_change {
            self.scoped_pages.clear();
            self.uncut = None;
            self.binding_view_revision += 1;
        }
        if let Some(room) = sampled_room
            && samples_available
        {
            let entered = sample_scope_changed;
            let reuse = !entered
                && !positions_changed
                && placement_updates == 0
                && !main_cut_changed
                && !reflected_cut_changed
                && page_changes.is_none();
            let mut samples = if entered {
                self.reset_aggregate();
                DemandSamples::new(room.root)
            } else {
                self.samples.take().expect("current sampled room")
            };
            let radial = self.main_volume.as_ref().unwrap().radial_demand();
            let reflected_radial = self
                .mirror_volume
                .as_ref()
                .map(|volume| volume.radial_demand());
            let reflected =
                mirror
                    .zip(reflected_radial.as_ref())
                    .map(|(view, radial)| samples::Projection {
                        view,
                        radial,
                        forest: forest[1].as_ref(),
                        channel: DemandView::Reflected,
                        owner: if stream.planar_lods {
                            DemandView::Reflected
                        } else {
                            DemandView::Main
                        },
                    });
            let projections = [
                Some(samples::Projection {
                    view: main,
                    radial: &radial,
                    forest: forest[0].as_ref(),
                    channel: DemandView::Main,
                    owner: DemandView::Main,
                }),
                reflected,
            ];
            let changed = if reuse {
                #[cfg(test)]
                {
                    samples.last_visited = 0;
                }
                debug!(target: "mundus_viewer::stream::demand_work", frame = self.application_frame,
                    draw_sets = 0, projected_draw_sets = 0, removed_draw_sets = 0,
                    groups = 0, exact_subjects = 0, changed_slots = 0,
                    meshes = self.meshes.len(), textures = self.textures.len(), reused = true, "placement demand updated");
                false
            } else {
                let untracked_change = placement_updates != 0
                    && placement_updates != stream.placement_demand_changes.revisions;
                samples.collect(
                    self,
                    room,
                    projections,
                    page_changes,
                    untracked_change,
                    entered || main_cut_changed,
                )
            };
            let mut refined = BTreeMap::new();
            samples.refine_textures(
                room,
                projections,
                [self.main_volume.as_ref(), self.mirror_volume.as_ref()],
                &mut refined,
            );
            if *self.texture_refinements != refined {
                self.texture_refinements = Arc::new(refined);
            }
            self.samples = Some(samples);
            self.aggregate_revision += u64::from(entered || changed);
            if entered {
                self.sampled_changes = None;
            }
            self.forest = forest;
            return true;
        }
        let left_samples = self.samples.take().is_some();
        self.aggregate_revision += 1;
        self.sampled_changes = None;
        if left_samples {
            self.reset_aggregate();
        }
        let mut scope_grew = false;
        for cut in forest.iter().flatten() {
            cut.projected_pages(|page| scope_grew |= self.scoped_pages.insert(page));
        }
        if scope_grew {
            self.uncut = None;
        }
        let cached = self.uncut.is_some();
        let append_only = !views_changed && !destructive_change && !scope_grew && !left_samples;
        let incremental = append_only && (cached || self.scoped_pages.is_empty());
        let views = DemandViews {
            main_space,
            main,
            portal,
            active,
            mirror,
            forest: &forest,
        };
        let mut scope = std::mem::take(&mut self.scoped_pages);
        let mut draw_sets = 0;
        let mut groups = 0;
        let mut collect = |demand: &mut Self, space, page, draws: &PlacementDraws| {
            draw_sets += 1;
            groups += draws.index.groups.len();
            demand.collect_draws(stream, &views, space, page, draws);
        };
        if incremental {
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.update.placement_demand.append").entered();
            if let Some(base) = &self.uncut {
                self.textures.clone_from(&base.textures);
                self.meshes.clone_from(&base.meshes);
                self.spatial_meshes.clone_from(&base.spatial_meshes);
            }
            if placement_updates != 0 {
                for (space, id) in additions {
                    if space == main_space && scope.contains(id) {
                        continue;
                    }
                    let page = &stream.resident[space].pages.as_ref().unwrap().resident[id];
                    for (draws, preparation) in page.sections() {
                        let projection_page =
                            (draws.root == page.draws.root || preparation.ready()).then_some(*id);
                        collect(self, space, projection_page, draws);
                    }
                }
            }
        } else {
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.update.placement_demand.rebuild").entered();
            self.textures.clear();
            self.meshes.clear();
            self.spatial_meshes.clear();
            for (space, room) in &stream.resident {
                collect(self, space.as_str(), None, &room.placements);
                if let Some(pages) = &room.pages {
                    for (&id, page) in &pages.resident {
                        if space != main_space || !scope.contains(&id) {
                            for (draws, preparation) in page.sections() {
                                let projection_page = (draws.root == page.draws.root
                                    || preparation.ready())
                                .then_some(id);
                                collect(self, space, projection_page, draws);
                            }
                        }
                    }
                }
            }
        }
        if !scope.is_empty() {
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.update.placement_demand.forest_pages").entered();
            if !cached || placement_updates != 0 {
                self.uncut = Some(UncutDemand {
                    textures: self.textures.clone(),
                    meshes: self.meshes.clone(),
                    spatial_meshes: self.spatial_meshes.clone(),
                });
            }
            let pages = stream
                .resident
                .get(main_space)
                .and_then(|room| room.pages.as_ref());
            scope.retain(|&id| {
                let Some(page) = pages.and_then(|pages| pages.resident.get(&id)) else {
                    return false;
                };
                for (draws, preparation) in page.sections() {
                    let projection_page =
                        (draws.root == page.draws.root || preparation.ready()).then_some(id);
                    collect(self, main_space, projection_page, draws);
                }
                true
            });
            self.visits.main_sparse_projection_rebuilds = usize::from(forest[0].is_some());
            self.visits.reflected_sparse_projection_rebuilds = usize::from(forest[1].is_some());
        }
        if let Some(forest) = &forest[0] {
            forest.for_each_coarse_mesh(|slot| {
                self.meshes
                    .entry(slot)
                    .or_default()
                    .add(DemandView::Main, 0)
            });
        }
        self.scoped_pages = scope;
        self.forest = forest;
        debug!(target: "mundus_viewer::stream::demand_work", frame = self.application_frame,
            placement_updates, main_changed, mirror_changed, portal_changed, main_cut_changed,
            reflected_cut_changed, incremental, scoped_pages = self.scoped_pages.len(), draw_sets, groups, meshes = self.meshes.len(),
            textures = self.textures.len(), "placement demand updated");
        true
    }

    fn reset_aggregate(&mut self) {
        self.textures.clear();
        self.meshes.clear();
        self.texture_refinements = Arc::default();
        self.spatial_meshes.clear();
        self.scoped_pages.clear();
        self.uncut = None;
    }

    fn collect_draws(
        &mut self,
        stream: &Stream,
        views: &DemandViews<'_>,
        space: &str,
        page: Option<PlacementPageId>,
        draws: &PlacementDraws,
    ) {
        let is_main = space == views.main_space;
        let owner = if is_main {
            DemandView::Main
        } else {
            DemandView::Portal
        };
        for (&slot, group) in &draws.mesh_groups {
            self.meshes.entry(slot).or_default().add(owner, 0);
            if group.spatial_count > 0 {
                self.spatial_meshes.insert(slot);
            }
        }
        if is_main {
            self.project_main_room(
                views.main,
                DemandView::Main,
                ForestProjectionPass::Main,
                views,
                page,
                draws,
            );
            if let Some(view) = views.mirror {
                let owner = if stream.planar_lods {
                    DemandView::Reflected
                } else {
                    DemandView::Main
                };
                self.project_main_room(
                    view,
                    owner,
                    ForestProjectionPass::Reflected,
                    views,
                    page,
                    draws,
                );
            }
        }
        if let Some((target, view)) = views.portal
            && target == space
        {
            if view.prefetch {
                for &slot in &draws.texture_slots {
                    self.textures
                        .entry(slot)
                        .or_default()
                        .add(DemandView::Portal, 1);
                }
            } else {
                let visits = self.project(
                    &draws.index,
                    view,
                    DemandView::Portal,
                    views.active && !is_main,
                );
                self.visits.portal_demand_subjects += visits;
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "projection and optional page receipt"
    )]
    fn project_main_room(
        &mut self,
        view: &TextureView,
        owner: DemandView,
        pass: ForestProjectionPass,
        views: &DemandViews<'_>,
        page: Option<PlacementPageId>,
        draws: &PlacementDraws,
    ) {
        let forest = views.forest[pass.index()].as_ref();
        let residual = page.and_then(|id| forest?.page(id, draws.root));
        let projection = residual.map_or(&draws.index, |page| &page.index);
        let visits = self.project(projection, view, owner, true);
        if self.trace_footprint_enabled()
            && let Some(receipt) = page.and_then(|id| {
                self.trace_page(pass, id, draws.root, forest.filter(|_| residual.is_some()))
            })
        {
            receipt.demand(draws.index.len(), projection.len(), visits);
        }
        match pass {
            ForestProjectionPass::Main if residual.is_some() => {
                self.visits.main_residual_demand_subjects += visits
            }
            ForestProjectionPass::Main => self.visits.main_original_demand_subjects += visits,
            ForestProjectionPass::Reflected => {
                self.visits.reflected_demand_subjects += visits;
                if residual.is_some() {
                    self.visits.reflected_residual_demand_subjects += visits;
                    self.visits.reflected_covered_demand_rows +=
                        draws.index.len() - projection.len();
                } else {
                    self.visits.reflected_original_demand_subjects += visits;
                }
            }
        }
    }

    pub(crate) fn restore_forest_sources(&mut self, stream: &Stream, revoked: [bool; 2]) {
        if !ForestProjectionPass::ALL
            .into_iter()
            .any(|pass| revoked[pass.index()] && self.forest(pass).is_some())
        {
            return;
        }
        let remaining = ForestProjectionPass::ALL.map(|pass| {
            let current = &self.forest[pass.index()];
            if revoked[pass.index()] && matches!(current, Some(ForestDemandCut::Legacy(_))) {
                None
            } else {
                current.clone()
            }
        });
        self.restore_projected(stream, remaining);
    }

    pub(crate) fn restore_update_scopes(&mut self, stream: &Stream, cache: &ForestProjectionCache) {
        self.restore_projected(stream, current_forest(Some(cache)));
        self.record_retained_texture_slots(Some(cache));
    }

    fn record_retained_texture_slots(&mut self, cache: Option<&ForestProjectionCache>) {
        let [main, reflected] = ForestProjectionPass::ALL.map(|pass| {
            self.forest_texture_pixels(pass, cache)
                .map_or(0, |floors| floors.len())
        });
        self.visits.main_retained_texture_slots = main;
        self.visits.reflected_retained_texture_slots = reflected;
    }

    fn restore_projected(&mut self, stream: &Stream, forest: [Option<ForestDemandCut>; 2]) {
        let Some(main) = self.previous.main.clone() else {
            return;
        };
        let main_space = self.previous.main_space.clone();
        let portal_space = self.previous.portal_space.clone();
        let portal = self.previous.portal.clone();
        let mirror = self.previous.mirror.clone();
        let earlier = self.visits;
        self.collect_projected(
            stream,
            &main_space,
            &main,
            portal.as_ref().map(|view| (portal_space.as_str(), view)),
            self.previous.active,
            mirror.as_ref(),
            forest,
        );
        self.visits.main_original_demand_subjects += earlier.main_original_demand_subjects;
        self.visits.main_residual_demand_subjects += earlier.main_residual_demand_subjects;
        self.visits.main_retained_texture_slots = earlier.main_retained_texture_slots;
        self.visits.main_sparse_projection_rebuilds += earlier.main_sparse_projection_rebuilds;
        self.visits.reflected_demand_subjects += earlier.reflected_demand_subjects;
        self.visits.reflected_original_demand_subjects +=
            earlier.reflected_original_demand_subjects;
        self.visits.reflected_residual_demand_subjects +=
            earlier.reflected_residual_demand_subjects;
        self.visits.reflected_covered_demand_rows += earlier.reflected_covered_demand_rows;
        self.visits.reflected_retained_texture_slots = earlier.reflected_retained_texture_slots;
        self.visits.reflected_sparse_projection_rebuilds +=
            earlier.reflected_sparse_projection_rebuilds;
        self.visits.portal_demand_subjects += earlier.portal_demand_subjects;
    }

    pub(crate) fn restore_if_forest_meshes_revoked(
        &mut self,
        stream: &Stream,
        geometry: &crate::geometry::MeshStream,
    ) -> [bool; 2] {
        let revoked = ForestProjectionPass::ALL.map(|pass| {
            self.forest(pass)
                .is_some_and(|cut| !cut.mesh_backing_is_current(stream, geometry))
        });
        if revoked.contains(&true) {
            self.restore_forest_sources(stream, revoked);
        }
        revoked
    }
}

fn moving_footprint(
    volume: &crate::texture::CullingVolume,
    bounds: [Vec3; 2],
    widths: Vec3,
    diameter: f64,
    motion: (f64, f64),
) -> (bool, u32) {
    if motion == (0.0, 0.0) {
        let pixels = volume.color_draw_pixels(bounds, widths, diameter);
        (pixels != 0, pixels)
    } else {
        let (_, pixels, inside) =
            volume.swept_footprint(bounds, diameter, widths, motion.0, motion.1);
        (inside, pixels)
    }
}

pub(super) fn trace_forest_visits() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MUNDUS_FOREST_MAIN_RECEIPTS").as_deref() == Ok("1"))
}

fn current_forest(cache: Option<&ForestProjectionCache>) -> [Option<ForestDemandCut>; 2] {
    ForestProjectionPass::ALL.map(|pass| {
        let cache = cache?;
        cache
            .scoped
            .current(pass)
            .cloned()
            .map(ForestDemandCut::Scoped)
            .or_else(|| cache.current(pass).cloned().map(ForestDemandCut::Legacy))
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "streaming inputs share the placement update"
)]
pub(crate) fn update_placement_demand(
    mut stream: ResMut<Stream>,
    pilot: Res<Pilot>,
    surface: Res<Surface>,
    viewport: crate::main_view::MainViewport,
    mirror: Option<Res<crate::render::water::Mirror>>,
    forest: Option<Res<ForestProjectionCache>>,
    textures: Option<Res<TextureStream>>,
    frame: Res<FrameCount>,
    mut demand: ResMut<PlacementDemand>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.placement_demand").entered();
    let started = bevy::log::tracing::enabled!(
        target: "mundus_viewer::stream::demand_work",
        bevy::log::Level::DEBUG
    )
    .then(std::time::Instant::now);
    let Some(size) = viewport.size() else {
        return;
    };
    let main = TextureView::main(transform(pilot.pose), size);
    // Keep the scene's immutable texture inputs available to later forest
    // reconciliation, which can resample an affected page in the same update.
    if demand.texture_refinement_sources.is_none() {
        demand.texture_refinement_sources =
            textures.as_deref().map(TextureStream::refinement_sources);
    }
    let portal = surface
        .texture_view
        .as_ref()
        .map(|(name, view)| (name.as_str(), view));
    demand.application_frame = frame.0;
    if receipts::requested().is_some() {
        demand.trace_eyes = [
            Some(surface.main_camera),
            mirror
                .as_deref()
                .and_then(crate::render::water::Mirror::forest_capture)
                .map(|capture| capture.link.mirror),
        ];
    }
    let rebuilt = demand.collect_projected(
        &stream,
        &pilot.space,
        &main,
        portal,
        surface.active,
        mirror
            .as_deref()
            .and_then(crate::render::water::Mirror::demand),
        current_forest(forest.as_deref()),
    );
    if demand.trace_footprint_enabled() {
        receipts::update_frame(frame.0, surface.main_camera, demand.revision, rebuilt);
    }
    demand.record_retained_texture_slots(forest.as_deref());
    if !stream.placement_demand_additions.is_empty() {
        stream.placement_demand_additions.clear();
    }
    stream.placement_demand_changes.clear();
    if let Some(started) = started {
        debug!(target: "mundus_viewer::stream::demand_work", frame = frame.0,
            demand_us = started.elapsed().as_micros() as u64, "placement demand CPU");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        portal::Candidate,
        stream::{MaterialTextures, PlacementSubject},
        texture::SubjectBounds,
    };
    use mundus_world::{Portal, PortalEndpoint, Pose, Primitive};

    #[test]
    fn reflected_projection_keeps_its_own_pixels_and_matches_legacy_room_demand() {
        let index = PlacementIndex::new(vec![PlacementSubject {
            textures: MaterialTextures::new([Some(3), Some(4), Some(5)]),
            mesh: Some(7),
            bounds: SubjectBounds::new(
                Transform::from_xyz(0., 4., -20.),
                Primitive::Box { size: [2.; 3] },
            ),
        }]);
        let main = TextureView::main(Transform::IDENTITY, UVec2::new(900, 600));
        let reflected = TextureView::reflected(
            Transform::from_xyz(0., 4., -10.),
            UVec2::new(900, 600),
            0.7,
            0.,
        );
        let mut split = PlacementDemand::default();
        let mut legacy = PlacementDemand::default();
        for demand in [&mut split, &mut legacy] {
            demand.project(&index, &main, DemandView::Main, true);
        }
        split.project(&index, &reflected, DemandView::Reflected, true);
        legacy.project(&index, &reflected, DemandView::Main, true);
        for (split, legacy) in [
            (&split.meshes[&7], &legacy.meshes[&7]),
            (&split.textures[&3], &legacy.textures[&3]),
            (&split.textures[&4], &legacy.textures[&4]),
            (&split.textures[&5], &legacy.textures[&5]),
        ] {
            assert!(split.reflected > split.main && split.main.is_some());
            assert_eq!(split.main_room(), legacy.main);
            assert_eq!(legacy.reflected, None);
        }
    }

    #[test]
    fn secondary_projection_changes_combined_pixels_without_expiring_main_pixels() {
        use std::{sync::Arc, time::Duration};
        let mut stream = Stream::new(Arc::new(mundus_vfs::Vfs::new(vec![])), Duration::ZERO);
        stream.static_mesh_batch_spatial_lod = true;
        let main = TextureView::main(Transform::IDENTITY, UVec2::new(900, 600));
        let close = TextureView::main(Transform::from_xyz(0.0, 0.0, -95.0), UVec2::new(900, 600));
        let mut demand = PlacementDemand::default();
        assert!(demand.collect(&stream, "room", &main, None, false, None));
        let draw = super::super::SpatialDraw::new(
            bevy::camera::primitives::Aabb::from_min_max(
                Vec3::new(-1.0, -1.0, -101.0),
                Vec3::new(1.0, 1.0, -99.0),
            ),
            Vec3::splat(2.0),
            0,
        );
        let pixels = demand.main_draw_pixels(&draw);
        assert!(pixels > 0);
        assert_eq!(
            demand.draw_pixels("room", false, (0.0, 0.0))(&draw, None),
            (true, pixels)
        );
        let main_revision = demand.main_revision;
        let combined_revision = demand.revision;

        assert!(demand.collect(&stream, "room", &main, None, false, Some(&close)));
        assert_eq!(demand.main_revision, main_revision);
        assert_ne!(demand.revision, combined_revision);
        assert_eq!(demand.main_draw_pixels(&draw), pixels);
        let combined = demand.draw_pixels("room", true, (0.0, 0.0));
        assert!(combined(&draw, Some((pixels != 0, pixels))).1 > pixels);
        assert_eq!(
            combined(&draw, Some((pixels != 0, pixels))),
            combined(&draw, None)
        );
    }

    #[test]
    fn repeated_and_optional_slots_match_independent_per_view_maxima() {
        let mut subjects = Vec::new();
        for i in 0..4096usize {
            let texture = [None, Some(1), Some(1), Some(2), None][i % 5];
            let mesh = [Some(3), Some(3), None, Some(4), None, Some(4), Some(5)][i % 7];
            let x = (i * 17 % 83) as f32 - 41.0;
            let z = (i * 11 % 103) as f32 - 75.0;
            let pose = Transform::from_xyz(x, (i % 23) as f32 - 12.0, z)
                .with_rotation(Quat::from_rotation_y(z * 0.13));
            let size = if i % 7 == 0 {
                [0.01, 0.04, 18.0]
            } else {
                [2.0, 1.0, 2.2]
            };
            let bounds = SubjectBounds::new(pose, Primitive::Box { size });
            subjects.push(PlacementSubject {
                textures: MaterialTextures::only_base_color(texture),
                mesh,
                bounds,
            });
        }
        let original: Vec<_> = subjects
            .iter()
            .map(|s| (s.textures.base_color(), s.mesh, s.bounds))
            .collect();
        let index = PlacementIndex::new(subjects);
        let main = TextureView::main(Transform::from_xyz(1., 1., 1.), UVec2::new(900, 600));
        let endpoint = |name: &str, translation, angle| PortalEndpoint {
            space: name.into(),
            pose: Pose {
                translation,
                rotation: Quat::from_rotation_y(angle).to_array(),
            },
        };
        let gate = Portal {
            id: "window".into(),
            a: endpoint("a", [0., 0., -3.], 0.4),
            b: endpoint("b", [0., -0.8, -10.], 0.9),
            half_size: [0.9, 0.6],
            frame_half_size: [1.0, 1.0],
        };
        let portal = main
            .portal(
                &Candidate {
                    portal: &gate,
                    source: &gate.a,
                    target: &gate.b,
                    visible: true,
                    demand: true,
                },
                Transform::from_xyz(0.5, 1.5, 0.0).with_rotation(Quat::from_rotation_y(-0.3)),
            )
            .unwrap();
        for portal_meshes in [false, true] {
            let mut demand = PlacementDemand::default();
            let mut textures = HashMap::new();
            let mut meshes = HashMap::new();
            for (view, is_main, include_mesh) in
                [(&main, true, true), (&portal, false, portal_meshes)]
            {
                let owner = if is_main {
                    DemandView::Main
                } else {
                    DemandView::Portal
                };
                demand.project(&index, view, owner, include_mesh);
                for &(texture, mesh, ref bounds) in &original {
                    if let Some(pixels) = view.pixels(bounds) {
                        if let Some(t) = texture {
                            let value = textures.entry((t, is_main)).or_insert(0u32);
                            *value = (*value).max(pixels);
                        }
                        if include_mesh && let Some(m) = mesh {
                            let value = meshes.entry((m, is_main)).or_insert(0u32);
                            *value = (*value).max(pixels);
                        }
                    }
                }
            }
            for (actual, expected) in [(&demand.textures, textures), (&demand.meshes, meshes)] {
                let pairs: HashMap<_, _> = actual
                    .iter()
                    .flat_map(|(&slot, value)| {
                        [(true, value.main), (false, value.portal)]
                            .into_iter()
                            .filter_map(move |(main, pixels)| Some(((slot, main), pixels?)))
                    })
                    .collect();
                assert_eq!(pairs, expected);
            }
        }
    }
}
