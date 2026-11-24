//! Select a camera-local certified prism from the raster-admitted placement
//! pages and one confirmed base terrain page. The selected draw can be an
//! overview tile; tracing is clipped to the base-page domain it certifies.
use crate::stream::ray_draws::MaterialMatch;
use crate::{
    Pilot, SceneIndex,
    frame_budget::FrameBudget,
    stream::{RayPageSet, Stream},
    terrain::{
        TerrainStream,
        ray::{TerrainRayGeometry, TerrainRayKey, TerrainRaySources},
    },
};
use bevy::camera::visibility::RenderLayers;
use bevy::prelude::*;
use mundus_world::{Bounds, PlacementPages, Sun, TerrainLayout};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Region {
    pub domain: Bounds,
    pub field: Bounds,
    pub coord: Option<[u32; 2]>,
}

impl Region {
    pub(super) fn new(
        world: Bounds,
        eye: Vec3,
        meters: f32,
        terrain: Option<TerrainLayout>,
    ) -> Option<Self> {
        if !world.contains(eye.to_array()) {
            return None;
        }
        let min = Vec3::from_array(world.min);
        let max = Vec3::from_array(world.max);
        let size = f64::from(meters);
        let snapped = (eye.as_dvec3() / size).floor() * size;
        let mut lo = snapped.as_vec3().max(min);
        let mut hi = (snapped + size).as_vec3().min(max);
        for axis in 0..3 {
            if max[axis] - min[axis] <= meters {
                lo[axis] = min[axis];
                hi[axis] = max[axis];
            } else if lo[axis] == max[axis] {
                lo[axis] = (max[axis] - meters).max(min[axis]);
            }
        }
        let mut domain_lo = lo;
        let mut domain_hi = hi;
        domain_lo.y = min.y;
        domain_hi.y = max.y;
        let mut coord = None;
        if let Some(layout) = terrain {
            let counts = layout.page_counts();
            let cell = std::array::from_fn(|a| {
                let x = f64::from(eye[[0, 2][a]]);
                let u = (x - f64::from(layout.origin[a]))
                    / (f64::from(layout.spacing) * f64::from(TerrainLayout::PAGE_CELLS));
                (u.floor() as u32).min(counts[a] - 1)
            });
            let [a, b] = layout.page_bounds(cell)?;
            for j in 0..2 {
                let i = [0, 2][j];
                if cell[j] > 0 {
                    domain_lo[i] = domain_lo[i].max(a[j]);
                }
                if cell[j] + 1 < counts[j] {
                    domain_hi[i] = domain_hi[i].min(b[j]);
                }
            }
            if (0..2).all(|j| domain_hi[[0, 2][j]] >= a[j] && domain_lo[[0, 2][j]] <= b[j]) {
                coord = Some(cell);
            }
            lo = lo.max(domain_lo);
            hi = hi.min(domain_hi);
        }
        if (hi - lo).min_element() <= 0. {
            return None;
        }
        Some(Self {
            domain: Bounds {
                min: domain_lo.to_array(),
                max: domain_hi.to_array(),
            },
            field: Bounds {
                min: lo.to_array(),
                max: hi.to_array(),
            },
            coord,
        })
    }
}

pub(super) fn overlaps(a: Bounds, b: Bounds) -> bool {
    (0..3).all(|i| a.min[i] <= b.max[i] && b.min[i] <= a.max[i])
}

pub(super) struct Input {
    pub exact_shadow_pages: bool,
    pub legacy_index_matches: bool,
    pub material: Option<AssetId<StandardMaterial>>,
    pub source: Arc<PlacementPages>,
    pub environment: Arc<super::environment::Environment>,
    pub pages: Arc<Vec<usize>>,
    pub draws: RayPageSet,
    pub region: Region,
    pub terrain: Option<(TerrainRayKey, Arc<TerrainRayGeometry>)>,
}

struct Plan {
    root: Entity,
    /// A prewarmed plan remains bound to its original primary eye on promotion.
    eye: Option<Entity>,
    crossing: u32,
    room_revision: u64,
    region: Region,
    source: Arc<PlacementPages>,
    cursor: usize,
    pages: Arc<Vec<usize>>,
    admission: Admission,
    failed: bool,
}

#[derive(Default)]
struct Admission {
    coarse_page: bool,
    set: RayPageSet,
    page: usize,
    binding: usize,
    material: MaterialMatch,
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.set.invalidate();
    }
}

struct Slice<Clock> {
    clock: Clock,
    start: Instant,
    limit: Duration,
    first: bool,
}

impl<Clock: FnMut() -> Instant> Slice<Clock> {
    fn new(limit: Duration, mut clock: Clock) -> Self {
        Self {
            start: clock(),
            clock,
            limit,
            first: true,
        }
    }
    fn remaining(&mut self) -> Duration {
        self.limit
            .saturating_sub((self.clock)().saturating_duration_since(self.start))
    }
    fn available(&mut self) -> bool {
        // Allow an indivisible first operation even on an overscheduled frame.
        std::mem::take(&mut self.first) || !self.remaining().is_zero()
    }
}

impl Plan {
    fn new(
        root: Entity,
        crossing: u32,
        room_revision: u64,
        region: Region,
        source: Arc<PlacementPages>,
    ) -> Self {
        Self {
            root,
            eye: None,
            crossing,
            room_revision,
            region,
            source,
            cursor: 0,
            pages: Arc::default(),
            admission: Admission::default(),
            failed: false,
        }
    }

    fn holds_for(
        &self,
        demand: Region,
        selected: &TerrainRayKey,
        current: Option<&TerrainRayKey>,
    ) -> bool {
        self.region != demand
            && self.admission.set.current()
            && selected.root == self.root
            && current == Some(selected)
    }
    fn same_owner(
        &self,
        root: Entity,
        crossing: u32,
        revision: u64,
        source: &Arc<PlacementPages>,
    ) -> bool {
        self.root == root
            && self.crossing == crossing
            && self.room_revision == revision
            && Arc::ptr_eq(&self.source, source)
    }

    fn scan(
        &mut self,
        bytes: u64,
        slice: &mut Slice<impl FnMut() -> Instant>,
    ) -> Result<bool, Status> {
        while let Some(page) = self.source.pages().get(self.cursor) {
            if !slice.available() {
                return Ok(false);
            }
            if overlaps(self.region.domain, page.bounds) {
                if (self.pages.len() + 1) as u64 * 32 > bytes {
                    self.failed = true;
                    return Err(Status::MetadataBudget);
                }
                Arc::get_mut(&mut self.pages)
                    .expect("manifest is private until complete")
                    .push(self.cursor);
            }
            self.cursor += 1;
        }
        Ok(true)
    }

    fn advance(
        &mut self,
        stream: &mut Stream,
        space: &str,
        bytes: u64,
        material: Option<super::albedo::Selection>,
        slice: &mut Slice<impl FnMut() -> Instant>,
    ) -> Result<bool, Status> {
        if !self.admission.set.current() {
            self.admission = Admission::default();
        }
        if !self.scan(bytes, slice)? {
            return Ok(false);
        }
        let admission = &mut self.admission;
        if admission.page == self.pages.len() {
            return Ok(true);
        }
        let candidates = material
            .filter(|s| s.alpha.is_opaque())
            .map(|s| stream.ray_material_candidates(s.textures, s.color));
        let masked_base = material
            .filter(|s| !s.alpha.is_opaque())
            .map(|s| self.source.source().1.base_objects[s.base].id.as_str());
        while let Some(&slot) = self.pages.get(admission.page) {
            if !slice.available() {
                return Ok(false);
            }
            let indexed = &self.source.pages()[slot];
            let page = stream
                .watch_ray_page(space, self.root, indexed.id, &admission.set, self.eye)
                .ok_or(Status::PlacementUnconfirmed(slot))?;
            admission.coarse_page |= !page.exact_lod0;
            if let Some(base) = masked_base {
                // Room streaming validated the payload's complete base inventory
                // against this descriptor. Every page still owns geometry coverage.
                // Only pages with this base owe an independent mask draw proof.
                if indexed
                    .bases
                    .binary_search_by(|id| id.as_str().cmp(base))
                    .is_ok()
                {
                    admission.material.merge(page.mask_material);
                }
            } else if let (Some(s), Some(candidates)) = (material, candidates) {
                while admission.binding < page.len()
                    && !matches!(admission.material, MaterialMatch::Ambiguous)
                {
                    if let Some(id) = page.material(admission.binding, s.texture)
                        && candidates.contains(&Some(id))
                    {
                        admission.material.record(id);
                    }
                    admission.binding += 1;
                    if admission.binding < page.len() && !slice.available() {
                        return Ok(false);
                    }
                }
            }
            admission.page += 1;
            admission.binding = 0;
        }
        Ok(true)
    }
}

/// Independent registrations only. Ordinary admission checks every page again
/// on promotion, using the same set for already warmed exclusive pages.
struct Successor {
    plan: Plan,
    eye: Entity,
    terrain: TerrainRayKey,
    next_page: usize,
    exclusive_ready: usize,
}

impl Successor {
    fn matches(&self, incumbent: &Plan, region: Region, eye: Entity, key: &TerrainRayKey) -> bool {
        self.eye == eye
            && &self.terrain == key
            && self.plan.region == region
            && self.plan.same_owner(
                incumbent.root,
                incumbent.crossing,
                incumbent.room_revision,
                &incumbent.source,
            )
    }

    fn warm(
        &mut self,
        incumbent: &Plan,
        stream: &mut Stream,
        space: &str,
        metadata_bytes: u64,
        slice: &mut Slice<impl FnMut() -> Instant>,
    ) {
        if !self.plan.admission.set.current() {
            self.plan.admission = Admission::default();
            self.next_page = 0;
            self.exclusive_ready = 0;
        }
        let available = metadata_bytes.saturating_sub(incumbent.pages.len() as u64 * 32);
        if self.plan.failed
            || slice.remaining().is_zero()
            || self.plan.scan(available, slice) != Ok(true)
        {
            return;
        }
        while let Some(&slot) = self.plan.pages.get(self.next_page) {
            if !slice.available() {
                return;
            }
            if incumbent.pages.binary_search(&slot).is_err() {
                if stream
                    .watch_ray_page(
                        space,
                        self.plan.root,
                        self.plan.source.pages()[slot].id,
                        &self.plan.admission.set,
                        Some(self.eye),
                    )
                    .is_none()
                {
                    return;
                }
                self.exclusive_ready += 1;
                debug!(target: "mundus_viewer::rtgi::receiver",
                    "ray_irradiance successor_page_ready space={space} coord={:?} root={:?} crossing={} eye={:?} slot={slot}",
                    self.plan.region.coord, self.plan.root, self.plan.crossing, self.eye);
            }
            self.next_page += 1;
        }
    }

    fn promote(mut self, space: &str) -> Option<Plan> {
        if self.plan.failed || !self.plan.admission.set.current() {
            return None;
        }
        info!(
            "ray_irradiance successor_promote space={space} coord={:?} terrain_generation={} scanned_manifest={} selected_pages={} exclusive_ready={}",
            self.plan.region.coord,
            self.terrain.generation,
            self.plan.cursor,
            self.plan.pages.len(),
            self.exclusive_ready
        );
        self.plan.eye = Some(self.eye);
        Some(self.plan)
    }
}

#[derive(Default, Resource)]
pub(super) struct Exterior {
    plan: Option<Plan>,
    successor: Option<Successor>,
    pub serial: u64,
    pub ready: Option<Arc<Input>>,
    status: Option<Status>,
    pub(super) retaining: bool,
}

#[derive(PartialEq, Eq, Debug)]
enum Status {
    AwaitingDepth,
    Scanning,
    TerrainUnconfirmed,
    PlacementUnconfirmed(usize),
    TerrainGeometry,
    Admitted,
    MetadataBudget,
}

impl Exterior {
    fn withdraw(&mut self) -> bool {
        self.retaining = false;
        self.successor = None;
        if self.plan.take().is_none() {
            return false;
        }
        self.ready = None;
        self.serial += 1;
        true
    }
    fn status(&mut self, status: Status, space: &str) {
        if self.status.as_ref() != Some(&status) {
            info!(
                "ray_irradiance receiver_status space={space} revision={} phase={status:?}",
                self.serial
            );
            self.status = Some(status);
        }
    }
}

pub(super) fn sun_matches(
    authored: Sun,
    pose: &Transform,
    global: &GlobalTransform,
    light: &DirectionalLight,
) -> bool {
    let [r, g, b] = authored.color;
    *pose == crate::environment::sun_transform(&authored)
        && *global == GlobalTransform::from(*pose)
        && light.illuminance == authored.illuminance
        && light.color == Color::srgb(r, g, b)
}

#[derive(bevy::ecs::system::SystemParam)]
pub(super) struct RasterSun<'w, 's> {
    suns: Query<
        'w,
        's,
        (
            &'static ChildOf,
            &'static Transform,
            &'static GlobalTransform,
            &'static DirectionalLight,
            &'static RenderLayers,
        ),
    >,
    roots: Query<'w, 's, (&'static Transform, &'static GlobalTransform), Without<ChildOf>>,
}

impl RasterSun<'_, '_> {
    pub(super) fn current(
        &self,
        root: Entity,
        authored: Option<Sun>,
        entity: Option<Entity>,
        layers: &RenderLayers,
    ) -> bool {
        self.roots.get(root).is_ok_and(|(pose, global)| {
            *pose == Transform::IDENTITY && *global == GlobalTransform::IDENTITY
        }) && authored
            .zip(entity)
            .and_then(|(sun, id)| Some((sun, self.suns.get(id).ok()?)))
            .is_some_and(|(sun, (parent, pose, global, light, light_layers))| {
                parent.parent() == root
                    && light_layers == layers
                    && sun_matches(sun, pose, global, light)
            })
    }
}

/// Poll confirmed draw identities before both launch and publication. Stable
/// regions visit only the selected manifest rows, without rereading payloads.
#[expect(
    clippy::too_many_arguments,
    reason = "Bevy injects the independent raster streams, main-camera demand and the mounted world index"
)]
pub(super) fn update(
    mut state: ResMut<Exterior>,
    rt: Res<super::Runtime>,
    published: Res<super::view::Published>,
    mut stream: ResMut<Stream>,
    terrain: Res<TerrainStream>,
    sources: Res<TerrainRaySources>,
    meshes: Res<Assets<Mesh>>,
    pilot: Res<Pilot>,
    receiver: Option<Res<super::receiver::Receiver>>,
    index: Res<SceneIndex>,
    sun_owner: RasterSun,
) {
    stream.ray_draw_allowance = Duration::from_micros(rt.settings.build_budget_us);
    let Some((root, source)) = stream
        .placement_page_source(&pilot.space)
        .map(|(r, s)| (r, s.clone()))
    else {
        state.withdraw();
        return;
    };
    let settings = &rt.settings;
    let limit = Duration::from_micros(settings.build_budget_us);
    let mut shared_slice = settings
        .prewarm_successor_pages
        .then(|| Slice::new(limit, Instant::now));
    let legacy_index_matches = stream.accepts_legacy_placement_index(&pilot.space, &source);
    if settings.far_sun && legacy_index_matches && source.terrain_layout().is_some() {
        let current = sun_owner.current(
            root,
            source.sun(),
            stream.exterior_sun(&pilot.space),
            &stream.layers(&pilot.space),
        );
        if !current {
            if state.withdraw() {
                info!(
                    "ray_irradiance fallback space={} reason=sun_owner_changed",
                    pilot.space
                );
            }
            return;
        }
    }
    let world = index.space(&pilot.space).unwrap().bounds;
    let layout = source.terrain_layout().copied();
    let focus = match &receiver {
        Some(receiver) => receiver.target(),
        None => Some(Vec3::from_array(pilot.pose.translation)),
    };
    let Some(region) = focus.and_then(|p| Region::new(world, p, settings.field_meters, layout))
    else {
        state.withdraw();
        if receiver.is_some() {
            state.status(Status::AwaitingDepth, &pilot.space);
        }
        return;
    };
    let state = &mut *state;
    let room_revision = stream.room_revision(&pilot.space);
    let plan = state
        .plan
        .as_ref()
        .filter(|p| p.same_owner(root, pilot.crossings, room_revision, &source));
    let anchor = receiver.as_ref().is_some_and(|r| r.supports(state.serial))
        && published.dark != Some(rt.serial);
    let live_incumbent = plan.is_some_and(|p| p.region != region)
        && (anchor || state.successor.is_some())
        && rt
            .owner
            .as_ref()
            .is_some_and(|o| o.exterior_revision == state.serial && o.draws_current())
        && !published.rejected(rt.serial)
        && state.ready.as_ref().is_some_and(|i| {
            let Some((key, _)) = &i.terrain else {
                return false;
            };
            let current = i
                .region
                .coord
                .and_then(|c| terrain.ray_page_at(&pilot.space, root, c));
            terrain.ray_layout(&pilot.space, root) == layout
                && plan.is_some_and(|p| p.holds_for(region, key, current.as_ref().map(|p| &p.key)))
        });
    let successor_owner = if live_incumbent && settings.prewarm_successor_pages {
        receiver
            .as_ref()
            .and_then(|r| r.eye())
            .filter(|eye| rt.owner.as_ref().is_some_and(|o| o.eye == *eye))
            .zip(
                region
                    .coord
                    .and_then(|coord| terrain.ray_page_at(&pilot.space, root, coord))
                    .map(|page| page.key),
            )
    } else {
        None
    };
    if state.successor.as_ref().is_some_and(|s| {
        !plan
            .zip(successor_owner.as_ref())
            .is_some_and(|(p, (eye, key))| s.matches(p, region, *eye, key))
    }) {
        state.successor = None;
    }
    if live_incumbent && anchor {
        let incumbent = plan.unwrap();
        if !state.retaining {
            info!(
                "ray_irradiance retain space={} generation={} field_coord={:?} new_focus={:?}",
                pilot.space, rt.serial, incumbent.region.coord, region.coord
            );
        }
        state.retaining = true;
        if let Some((eye, key)) = successor_owner {
            let candidate = state.successor.get_or_insert_with(|| {
                debug!(target: "mundus_viewer::rtgi::receiver", "ray_irradiance successor_request space={} incumbent_generation={} coord={:?} terrain_generation={} eye={eye:?}",
                    pilot.space, rt.serial, region.coord, key.generation);
                Successor {
                    plan: Plan::new(root, pilot.crossings, room_revision, region, source.clone()),
                    eye,
                    terrain: key,
                    next_page: 0,
                    exclusive_ready: 0,
                }
            });
            let slice = shared_slice
                .as_mut()
                .expect("successor uses the shared elapsed allowance");
            candidate.warm(
                incumbent,
                &mut stream,
                &pilot.space,
                settings.geometry_bytes,
                slice,
            );
            stream.ray_draw_allowance = slice.remaining();
        }
        return;
    }
    state.retaining = false;
    if plan.is_none_or(|p| p.region != region) {
        let warmed = state.successor.take().and_then(|s| s.promote(&pilot.space));
        state.serial += 1;
        state.ready = None;
        if receiver.is_some() {
            state.status = None;
            state.status(Status::Scanning, &pilot.space);
            info!(
                "ray_irradiance receiver_region space={} revision={} crossing={} eye={:?} receiver={:?} coord={:?} field_min={:?} field_max={:?}",
                pilot.space,
                state.serial,
                pilot.crossings,
                pilot.pose.translation,
                focus.unwrap().to_array(),
                region.coord,
                region.field.min,
                region.field.max
            );
        }
        state.plan = Some(warmed.unwrap_or_else(|| {
            Plan::new(root, pilot.crossings, room_revision, region, source.clone())
        }));
    }
    let plan = state.plan.as_mut().unwrap();
    if plan.failed {
        return;
    }
    let mut slice = shared_slice.unwrap_or_else(|| Slice::new(limit, Instant::now));
    let page = region
        .coord
        .and_then(|coord| terrain.ray_page_at(&pilot.space, root, coord));
    let current = region.coord.is_none()
        || (page.is_some() && terrain.ray_layout(&pilot.space, root) == layout);
    if let Some(input) = &state.ready {
        let matching_page = page.as_ref().map(|p| &p.key) == input.terrain.as_ref().map(|(k, _)| k);
        if current && matching_page && input.draws.current() {
            return;
        }
        state.ready = None;
        state.serial += 1;
    }
    stream.ray_draw_allowance = Duration::ZERO;
    match plan.advance(
        &mut stream,
        &pilot.space,
        settings.geometry_bytes,
        rt.material,
        &mut slice,
    ) {
        Ok(true) => {}
        Ok(false) => return,
        Err(status) => {
            if matches!(status, Status::PlacementUnconfirmed(_)) {
                stream.ray_draw_allowance = slice.remaining();
            }
            if status == Status::MetadataBudget {
                warn!(
                    "ray_irradiance selection exceeds geometry metadata budget space={}",
                    pilot.space
                );
            }
            if receiver.is_some() {
                state.status(status, &pilot.space);
            }
            return;
        }
    }
    if !current {
        if receiver.is_some() {
            state.status(Status::TerrainUnconfirmed, &pilot.space);
        }
        return;
    }
    let Some(environment) = stream.placement_environment(&pilot.space, root, &source) else {
        plan.failed = true;
        warn!(
            "ray_irradiance fallback space={} reason=environment_bounds_unavailable",
            pilot.space
        );
        return;
    };
    let captured = if let Some(page) = page {
        if !slice.available() {
            return;
        }
        let remaining = slice.remaining();
        let mut budget = FrameBudget::new(remaining, Instant::now);
        let Some(data) = sources.capture(&page, &meshes, &mut budget) else {
            if receiver.is_some() {
                state.status(Status::TerrainGeometry, &pilot.space);
            }
            return;
        };
        let bounds = page.bounds();
        info!(
            "ray_irradiance terrain space={} tile={:?} generation={} min={:?} max={:?} vertices={} triangles={}",
            pilot.space,
            page.key.tile,
            page.key.generation,
            bounds.min(),
            bounds.max(),
            data.positions.len(),
            data.indices.len() / 3
        );
        Some((page.key, data))
    } else {
        None
    };
    let bytes = sources.resident_bytes();
    info!(
        "ray_irradiance admitted space={} root={root:?} revision={} manifest_pages={} selected_pages={} base_coord={:?} terrain_raw_bytes={} terrain_positioned_bytes={}",
        pilot.space,
        state.serial,
        source.pages().len(),
        plan.pages.len(),
        region.coord,
        bytes.0,
        bytes.1
    );
    state.ready = Some(Arc::new(Input {
        exact_shadow_pages: !plan.admission.coarse_page && captured.is_none(),
        legacy_index_matches,
        material: plan.admission.material.unique(),
        draws: plan.admission.set.clone(),
        source: source.clone(),
        environment: environment.clone(),
        pages: plan.pages.clone(),
        region,
        terrain: captured,
    }));
    if receiver.is_some() {
        state.status(Status::Admitted, &pilot.space);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_page_ambiguity_keeps_its_geometry_lease_without_poisoning_mask_material() {
        use crate::stream::placement_page_tests::{acknowledge, cooked_ray_pages, reprepare};

        let (_scratch, mut app, space) = cooked_ray_pages();
        let mut stream = app.world_mut().resource_mut::<Stream>();
        let (root, source) = stream.placement_page_source(&space).unwrap();
        let source = source.clone();
        let indexed = source
            .pages()
            .iter()
            .find(|p| p.bounds.contains([0., 1., 3.]))
            .unwrap();
        let page = indexed.id;
        let world = source.source().1;
        let slot = |present| {
            world
                .base_objects
                .iter()
                .position(|b| indexed.bases.contains(&b.id) == present)
                .unwrap()
        };
        let region = Region {
            domain: indexed.bounds,
            field: indexed.bounds,
            coord: None,
        };
        let selection = |base| super::super::albedo::Selection {
            base,
            mesh: 0,
            texture: 0,
            textures: crate::stream::material_textures::MaterialTextures::new([
                Some(0),
                None,
                None,
            ]),
            color: [1.; 3],
            alpha: mundus_world::BaseAlpha::Mask { cutoff: 0.5 },
        };
        for present in [false, true] {
            let mut plan = Plan::new(root, 0, 0, region, source.clone());
            assert_eq!(
                plan.advance(
                    &mut stream,
                    &space,
                    1024,
                    Some(selection(slot(present))),
                    &mut Slice::new(Duration::from_secs(1), Instant::now)
                ),
                Ok(true)
            );
            assert!(matches!(
                (present, plan.admission.material),
                (false, MaterialMatch::Empty) | (true, MaterialMatch::Ambiguous)
            ));
            assert!(plan.admission.set.current());
            reprepare(&mut stream, &space, page);
            assert!(!plan.admission.set.current());
            acknowledge(&mut stream, &space, page);
        }
    }
    use crate::stream::placement_page_tests::{acknowledge, cooked_ray_pages, reprepare, retire};
    use bevy::ecs::system::RunSystemOnce;

    #[test]
    fn ray_albedo_requires_one_actual_raster_binding() {
        let mut assets = Assets::<StandardMaterial>::default();
        let [a, b] = std::array::from_fn(|_| assets.add(StandardMaterial::default()));
        let mut selected = MaterialMatch::default();
        assert_eq!(selected.unique(), None);
        selected.record(a.id());
        selected.record(a.id());
        assert_eq!(selected.unique(), Some(a.id()));
        selected.record(b.id());
        selected.record(a.id());
        assert_eq!(selected.unique(), None);
    }

    #[test]
    fn successor_warms_its_exclusive_cooked_page_and_promotes_the_pending_ticket() {
        use crate::stream::{
            placement_page_tests::clear_ray_acknowledgement, ray_draws::pending_acknowledgement,
        };

        let (_scratch, mut app, space) = cooked_ray_pages();
        let mut stream = app.world_mut().resource_mut::<Stream>();
        let (root, source) = stream.placement_page_source(&space).unwrap();
        let source = source.clone();
        let region = |min, max| {
            let bounds = Bounds {
                min: [min, -5., -5.],
                max: [max, 10., 10.],
            };
            Region {
                field: bounds,
                domain: bounds,
                coord: None,
            }
        };
        let eye = Entity::PLACEHOLDER;
        let terrain = TerrainRayKey {
            space: space.as_str().into(),
            root,
            room_revision: 0,
            tile: crate::terrain::ray::TerrainRayTile::Near {
                coord: [0, 0],
                lod: mundus_world::TerrainLod::Fine,
            },
            generation: 2,
            edit_epoch: 0,
            material: default(),
        };
        let generous = || Slice::new(Duration::from_secs(1), Instant::now);
        let mut incumbent = Plan::new(root, 0, 0, region(-12., 7.), source.clone());
        assert_eq!(
            incumbent.advance(&mut stream, &space, 1024, None, &mut generous()),
            Ok(true)
        );
        let incumbent_set = incumbent.admission.set.clone();
        let demand = region(0., 5002.);
        let candidate = || Successor {
            plan: Plan::new(root, 0, 0, demand, source.clone()),
            eye,
            terrain: terrain.clone(),
            next_page: 0,
            exclusive_ready: 0,
        };
        let far = source
            .pages()
            .iter()
            .find(|p| p.bounds.contains([5000., 1., 3.]))
            .unwrap()
            .id;
        clear_ray_acknowledgement(&mut stream, &space, far);
        let mut b = candidate();
        b.warm(
            &incumbent,
            &mut stream,
            &space,
            1024,
            &mut Slice::new(Duration::ZERO, Instant::now),
        );
        assert_eq!(b.plan.cursor, 0);
        let mut now = Instant::now();
        let mut elapsed = Slice::new(Duration::from_micros(3), || {
            let sample = now;
            now += Duration::from_micros(2);
            sample
        });
        b.warm(&incumbent, &mut stream, &space, 1024, &mut elapsed);
        assert_eq!(b.plan.cursor, 1);
        b.warm(
            &incumbent,
            &mut stream,
            &space,
            incumbent.pages.len() as u64 * 32,
            &mut generous(),
        );
        assert!(b.plan.failed && incumbent_set.current());
        let mut b = candidate();
        b.warm(&incumbent, &mut stream, &space, 1024, &mut generous());
        assert_eq!(b.plan.pages.len(), 2);
        assert_eq!(
            b.next_page, 1,
            "shared page skipped before successor-exclusive wait"
        );
        let old = pending_acknowledgement(&mut stream, &space, far);
        assert!(!b.matches(&incumbent, region(5000., 10000.), eye, &terrain));
        assert!(!b.matches(&incumbent, demand, root, &terrain));
        let mut edited = terrain.clone();
        edited.edit_epoch += 1;
        assert!(!b.matches(&incumbent, demand, eye, &edited));
        incumbent.crossing += 1;
        assert!(!b.matches(&incumbent, demand, eye, &terrain));
        incumbent.crossing -= 1;
        drop(b);
        assert!(!old() && incumbent_set.current());
        let mut b = candidate();
        b.warm(&incumbent, &mut stream, &space, 1024, &mut generous());
        assert!(pending_acknowledgement(&mut stream, &space, far)());
        b.warm(&incumbent, &mut stream, &space, 1024, &mut generous());
        assert_eq!(b.exclusive_ready, 1);
        reprepare(&mut stream, &space, far);
        assert!(incumbent_set.current() && b.promote(&space).is_none());
        acknowledge(&mut stream, &space, far);
        clear_ray_acknowledgement(&mut stream, &space, far);
        let mut b = candidate();
        b.warm(&incumbent, &mut stream, &space, 1024, &mut generous());
        let pending = pending_acknowledgement(&mut stream, &space, far);
        b.warm(&incumbent, &mut stream, &space, 1024, &mut generous());
        assert!(incumbent_set.current());
        assert_eq!(b.plan.admission.page, 0);
        assert!(b.matches(&incumbent, demand, eye, &terrain));
        let mut promoted = b.promote(&space).unwrap();
        assert_eq!(promoted.eye, Some(eye));
        drop(incumbent);
        assert!(!incumbent_set.current() && pending());
        assert_eq!(
            promoted.advance(&mut stream, &space, 1024, None, &mut generous()),
            Ok(true)
        );
        let selected = promoted.admission.set.clone();
        retire(&mut stream, &space, far);
        assert!(!selected.current());
    }

    #[test]
    fn cooked_selected_draws_resume_validate_and_withdraw_independently() {
        use super::super::{
            Owner,
            albedo::suppress_stale_volume,
            view::{Published, Volume},
        };
        let (_scratch, mut app, space) = cooked_ray_pages();
        let mut stream = app.world_mut().resource_mut::<Stream>();
        let (root, source) = stream.placement_page_source(&space).unwrap();
        let bounds = Bounds {
            min: [-11., -1., -1.],
            max: [11., 7., 13.],
        };
        let mut plan = Plan {
            root,
            eye: None,
            crossing: 0,
            room_revision: 0,
            region: Region {
                domain: bounds,
                field: bounds,
                coord: None,
            },
            source: source.clone(),
            cursor: 0,
            pages: Arc::default(),
            admission: default(),
            failed: false,
        };
        let mut now = Instant::now();
        let mut step = |plan: &mut Plan, stream: &mut Stream| {
            let mut slice = Slice::new(Duration::from_micros(1), || {
                let stamp = now;
                now += Duration::from_micros(2);
                stamp
            });
            plan.advance(stream, &space, 1 << 20, None, &mut slice)
        };
        for _ in 0..plan.source.pages().len() {
            assert_eq!(step(&mut plan, &mut stream), Ok(false));
        }
        assert_eq!(plan.pages.len(), 2);
        assert_eq!(plan.admission.page, 0);
        assert_eq!(step(&mut plan, &mut stream), Ok(false));
        assert_eq!(plan.admission.page, 1);
        let first_slot = plan.pages[0];
        let first = plan.source.pages()[first_slot].id;
        let far = plan
            .source
            .pages()
            .iter()
            .find(|p| p.bounds.contains([5000., 1., 3.]))
            .unwrap()
            .id;
        let retired = plan.admission.set.clone();
        reprepare(&mut stream, &space, first);
        assert!(!retired.current());
        assert_eq!(
            step(&mut plan, &mut stream),
            Err(Status::PlacementUnconfirmed(first_slot))
        );
        assert_eq!(plan.admission.page, 0);
        acknowledge(&mut stream, &space, first);
        assert_eq!(step(&mut plan, &mut stream), Ok(false));
        let current = plan.admission.set.clone();
        reprepare(&mut stream, &space, far);
        retire(&mut stream, &space, far);
        assert!(current.current());
        assert_eq!(step(&mut plan, &mut stream), Ok(true));
        assert!(current.current());
        assert!(!retired.current());
        let cut = TerrainRayKey {
            space: space.as_str().into(),
            root,
            room_revision: 0,
            tile: crate::terrain::ray::TerrainRayTile::Overview {
                tile: mundus_world::TerrainTile {
                    level: 3,
                    coord: [1, 8],
                },
                stitch_mask: 4,
            },
            generation: 2,
            edit_epoch: 0,
            material: default(),
        };
        // A region change alone does not claim another watch on the shared
        // page. The existing selection remains usable at its own coordinate.
        let mut adjacent = plan.region;
        adjacent.field.min[0] = bounds.max[0];
        adjacent.field.max[0] += 22.;
        assert!(plan.holds_for(adjacent, &cut, Some(&cut)));
        assert!(!plan.holds_for(plan.region, &cut, Some(&cut)));
        let mut replacement = cut.clone();
        replacement.tile = crate::terrain::ray::TerrainRayTile::Overview {
            tile: mundus_world::TerrainTile {
                level: 3,
                coord: [1, 8],
            },
            stitch_mask: 0,
        };
        assert!(!plan.holds_for(adjacent, &cut, Some(&replacement)));
        replacement = cut.clone();
        replacement.edit_epoch += 1;
        assert!(!plan.holds_for(adjacent, &cut, Some(&replacement)));
        assert!(!plan.holds_for(adjacent, &cut, None));
        // A ready generation survives future (expired) slices without rescanning.
        assert_eq!(step(&mut plan, &mut stream), Ok(true));
        let owner = Owner {
            mounted_skin_root: None,
            skin_pose: None,
            spot: None,
            draws: Some(current),
            albedo: None,
            uncertain_caster: None,
            exterior_revision: 1,
            space: space.clone(),
            revision: 0,
            crossing: 0,
            layers: RenderLayers::layer(1),
            eye: root,
        };
        let mut published = Published::default();
        published.volume = Some(Volume {
            owner: owner.clone(),
            generation: 7,
            atlas: default(),
            physical: crate::rtgi::atlas::Physical::test_value(),
            probe: root,
        });
        published.expected = Some(7);
        published.acknowledge(7);
        assert!(published.capture_ready() && owner.dispatch_current(&published, 7));
        retire(&mut stream, &space, first);
        assert!(!plan.holds_for(adjacent, &cut, Some(&cut)));
        assert!(!published.capture_ready());
        assert!(!owner.dispatch_current(&published, 7));
        let mut render = World::new();
        render.insert_resource(published);
        render.run_system_once(suppress_stale_volume).unwrap();
        let p = render.resource::<Published>();
        p.acknowledge(7);
        assert!(p.rejected(7));
        assert_eq!(
            step(&mut plan, &mut stream),
            Err(Status::PlacementUnconfirmed(first_slot))
        );
    }

    #[test]
    fn sun_must_match_authored_local_and_global_pose_and_illuminance() {
        let sun = Sun {
            direction: [0.6, -0.8, 0.],
            illuminance: 25.,
            color: [1., 0.5, 0.1],
            shadows: true,
            shadow_distance: 128.,
        };
        let pose = crate::environment::sun_transform(&sun);
        let mut light = DirectionalLight {
            illuminance: 25.,
            color: Color::srgb(1., 0.5, 0.1),
            ..default()
        };
        let global = GlobalTransform::from(pose);
        assert!(sun_matches(sun, &pose, &global, &light));
        assert!(!sun_matches(sun, &pose, &GlobalTransform::IDENTITY, &light));
        assert!(!sun_matches(sun, &Transform::IDENTITY, &global, &light));
        light.illuminance = 0.;
        assert!(!sun_matches(sun, &pose, &global, &light));
    }

    #[test]
    fn domains_follow_camera_without_claiming_adjacent_terrain() {
        let world = Bounds {
            min: [-128., -16., -128.],
            max: [128., 256., 128.],
        };
        let terrain = TerrainLayout {
            origin: [-24., -24.],
            spacing: 1.,
            dimensions: [49, 33],
        };
        let center = Region::new(world, Vec3::new(0., 8., -3.), 64., Some(terrain)).unwrap();
        assert_eq!(center.coord, Some([1, 1]));
        assert_eq!(center.domain.min, [0., -16., -8.]);
        assert_eq!(center.domain.max, [8., 256., 0.]);
        assert_eq!(center.field.max, [8., 64., 0.]);
        let adjacent = Region::new(world, Vec3::new(9., 8., -3.), 64., Some(terrain)).unwrap();
        assert_eq!(adjacent.coord, Some([2, 1]));
        assert_eq!(adjacent.domain.min[0], 8.);
        assert!(adjacent != center);
        let outside = Region::new(world, Vec3::new(128., 8., 100.), 64., Some(terrain)).unwrap();
        assert!(outside.coord.is_none());
        assert_eq!(outside.field.max[0], 128.);
        assert!(!overlaps(center.domain, outside.domain));
    }
}
