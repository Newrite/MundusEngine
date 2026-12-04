//! Selected immutable rigid draws have a render identity even when ordinary
//! camera culling deliberately omits their per-view mesh instance.
use super::*;
use crate::frame_budget::FrameBudget;
use bevy::{
    camera::visibility::VisibleEntities,
    ecs::{change_detection::Tick, world::EntityRef},
    mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh},
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        material_bind_groups::MaterialBindGroupAllocators, mesh::allocator::MeshAllocator,
        render_resource::BufferId,
    },
};
use std::{
    any::TypeId,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

const PENDING: u8 = 0;
const READY: u8 = 1;
const REVOKED: u8 = 2;

#[derive(Clone, Copy, Default)]
pub(crate) enum MaterialMatch {
    #[default]
    Empty,
    Unique(AssetId<StandardMaterial>),
    Ambiguous,
}

impl MaterialMatch {
    pub(crate) fn record(&mut self, id: AssetId<StandardMaterial>) {
        match self {
            Self::Empty => *self = Self::Unique(id),
            Self::Unique(previous) if *previous != id => *self = Self::Ambiguous,
            _ => {}
        }
    }
    pub(crate) fn merge(&mut self, other: Self) {
        match other {
            Self::Empty => {}
            Self::Unique(id) => self.record(id),
            Self::Ambiguous => *self = Self::Ambiguous,
        }
    }

    pub(crate) fn unique(&self) -> Option<AssetId<StandardMaterial>> {
        if let Self::Unique(id) = self {
            Some(*id)
        } else {
            None
        }
    }
}

pub(super) struct Ticket {
    pub(super) mask_material: std::sync::OnceLock<MaterialMatch>,
    pub(super) exact_lod0: std::sync::OnceLock<bool>,
    state: AtomicU8,
    set: Weak<AtomicBool>,
}

impl Ticket {
    pub(super) fn new(set: Weak<AtomicBool>) -> Self {
        Self {
            mask_material: Default::default(),
            exact_lod0: Default::default(),
            state: AtomicU8::new(PENDING),
            set,
        }
    }
    pub(super) fn live(&self) -> bool {
        self.state.load(Ordering::Acquire) != REVOKED
            && self
                .set
                .upgrade()
                .is_some_and(|s| !s.load(Ordering::Acquire))
    }
    pub(super) fn ready(&self) -> bool {
        self.live() && self.state.load(Ordering::Acquire) == READY
    }
    fn accept(&self) -> bool {
        self.live()
            && self
                .state
                .compare_exchange(PENDING, READY, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
    pub(super) fn revoke(&self) {
        if self.state.swap(REVOKED, Ordering::AcqRel) == READY
            && let Some(s) = self.set.upgrade()
        {
            s.store(true, Ordering::Release);
        }
    }
}

pub(super) struct Owner<'a> {
    pub space: &'a str,
    pub room: Entity,
    pub layer: usize,
    pub view: RoomView,
    pub id: PlacementPageId,
    pub source: &'a Arc<PlacementPages>,
    pub revision: u64,
}

#[derive(Component)]
pub(crate) struct Guard {
    ticket: Arc<Ticket>,
    // The authored product is immutable; a new placement identity requires
    // a fresh receipt even if someone reuses both physical asset handles.
    record: Arc<Placement>,
    page: Entity,
    layer: usize,
    mesh: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    texture: Option<AssetId<Image>>,
    identity_tick: Tick,
}

impl Guard {
    pub(crate) fn admitted(&self, pages: &RayPageSet) -> bool {
        pages.owns(&self.ticket.set)
            && self.ticket.ready()
            && self.ticket.exact_lod0.get() == Some(&true)
    }
    fn matches(
        &self,
        entity: EntityRef,
        materials: &Assets<StandardMaterial>,
        index: &SceneIndex,
    ) -> bool {
        let Some(identity) = entity.get::<PlacementIdentity>() else {
            return false;
        };
        let Some(base) = index
            .2
            .bases
            .get(&identity.record.base)
            .map(|&i| &index.0.render_bases()[i])
        else {
            return false;
        };
        let authored = transform(self.record.pose);
        let [r, g, b] = base.color;
        Arc::ptr_eq(&identity.record, &self.record)
            && entity
                .get_change_ticks::<PlacementIdentity>()
                .is_some_and(|t| t.changed == self.identity_tick)
            && entity
                .get::<ChildOf>()
                .is_some_and(|p| p.parent() == self.page)
            && entity.get::<Mesh3d>().is_some_and(|m| m.id() == self.mesh)
            && entity
                .get::<MeshMaterial3d<StandardMaterial>>()
                .is_some_and(|m| m.id() == self.material)
            && entity.get::<RenderLayers>() == Some(&RenderLayers::layer(self.layer))
            && entity.get::<InheritedVisibility>().is_some_and(|v| v.get())
            && entity
                .get::<Visibility>()
                .is_some_and(|v| *v != Visibility::Hidden)
            && entity.get::<Transform>() == Some(&authored)
            && entity.get::<GlobalTransform>() == Some(&GlobalTransform::from(authored))
            && !entity.contains::<StaticMeshInstances>()
            && !entity.contains::<NotShadowCaster>()
            && !entity.contains::<SkinnedMesh>()
            && !entity.contains::<MeshMorphWeights>()
            && materials.get(self.material).is_some_and(|m| {
                crate::rtgi::raster_caster(base.alpha, m)
                    && m.base_color == Color::srgb(r, g, b)
                    && m.base_color_texture.as_ref().map(Handle::id) == self.texture
                    && self.texture.is_some() == base.base_color_texture.is_some()
            })
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.ticket.revoke();
    }
}

type ChangedDraw = Or<(
    Changed<PlacementIdentity>,
    Changed<ChildOf>,
    Changed<Mesh3d>,
    Changed<MeshMaterial3d<StandardMaterial>>,
    Changed<RenderLayers>,
    Changed<Visibility>,
    Changed<InheritedVisibility>,
    Changed<Transform>,
    Changed<GlobalTransform>,
    Added<StaticMeshInstances>,
    Added<NotShadowCaster>,
    Added<SkinnedMesh>,
    Added<MeshMorphWeights>,
)>;
type MissingDraw = Or<(
    Without<PlacementIdentity>,
    Without<ChildOf>,
    Without<Mesh3d>,
    Without<MeshMaterial3d<StandardMaterial>>,
    Without<RenderLayers>,
    Without<Visibility>,
    Without<InheritedVisibility>,
    Without<Transform>,
    Without<GlobalTransform>,
)>;

type ChangedBinding = Or<(ChangedDraw, MissingDraw)>;

fn check_changes(
    changed: Extract<Query<(EntityRef, &Guard), ChangedBinding>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    index: Extract<Res<SceneIndex>>,
) {
    for (draw, guard) in &changed {
        if guard.ticket.live() && !guard.matches(draw, &materials, &index) {
            guard.ticket.revoke();
        }
    }
}

type AssetsKey = (AssetId<Mesh>, AssetId<StandardMaterial>);

#[derive(PartialEq)]
struct GpuBinding {
    vertices: (BufferId, std::ops::Range<u32>),
    indices: Option<(BufferId, std::ops::Range<u32>)>,
}

struct BindingState {
    alpha: BaseAlpha,
    color: Color,
    image: Option<AssetId<Image>>,
    render_method: bevy::material::OpaqueRendererMethod,
    previous: Option<GpuBinding>,
}

impl BindingState {
    fn matches(&self, material: &StandardMaterial) -> bool {
        crate::rtgi::raster_caster(self.alpha, material)
            && material.base_color == self.color
            && material.base_color_texture.as_ref().map(Handle::id) == self.image
            && material.base_color_channel == Default::default()
            && material.uv_transform == bevy::math::Affine2::IDENTITY
            && material.depth_bias == 0.0
            && material.opaque_render_method == self.render_method
    }
}

struct Page {
    ticket: Arc<Ticket>,
    space: String,
    room: Entity,
    id: PlacementPageId,
    view: RoomView,
    layer: usize,
    source: Weak<PlacementPages>,
    revision: u64,
    crossing: u32,
    entities: Vec<Entity>,
    mask_material: MaterialMatch,
    exact_lod0: bool,
    bindings: HashMap<AssetsKey, BindingState>,
    complete: bool,
}

impl Page {
    fn view_current(&self, world: &World, page: Entity) -> bool {
        let pilot = world.resource::<Pilot>();
        pilot.space == self.space
            && pilot.crossings == self.crossing
            && world
                .get::<crate::render::MainEye>(self.view.camera)
                .is_some()
            && world.get::<RenderLayers>(self.view.camera)
                == Some(&RenderLayers::layer(self.layer).with(0))
            && world
                .get::<ChildOf>(page)
                .is_some_and(|p| p.parent() == self.room)
            && [page, self.room].into_iter().all(|e| {
                world.get::<Transform>(e) == Some(&Transform::IDENTITY)
                    && world.get::<GlobalTransform>(e) == Some(&GlobalTransform::IDENTITY)
                    && world.get::<InheritedVisibility>(e).is_some_and(|v| v.get())
            })
    }

    fn owns(&self, world: &World, page: Entity) -> bool {
        if !self.ticket.live() || !self.view_current(world, page) {
            return false;
        }
        let Some(room) = world.resource::<Stream>().resident.get(&self.space) else {
            return false;
        };
        let Some(pages) = &room.pages else {
            return false;
        };
        room.root == self.room
            && room.layer == self.layer
            && room.revision == self.revision
            && room.requested_revision == self.revision
            && pages
                .packed_source()
                .is_some_and(|source| self.source.as_ptr() == Arc::as_ptr(source))
            && pages.resident.get(&self.id).is_some_and(|d| {
                d.draws.root == page
                    && matches!(d.preparation, Preparation::Ready(v) if v == self.view)
            })
    }
}

#[derive(Resource)]
pub(crate) struct Proofs {
    masked_base: Option<usize>,
    pages: HashMap<Entity, Page>,
    geometry_bytes: u64,
    charged: u64,
    // Only selected streamed products modified in place need quarantine.
    // An ordinary LOD publishes a new generational mesh handle.
    altered_meshes: BTreeSet<AssetId<Mesh>>,
    retired: Vec<(Arc<Ticket>, Vec<Entity>)>,
}

// Reserve per draw even when several draws share one prepared material/mesh.
// Covers a tag, its entity in the pruning list and its hash-table entry.
const DRAW_BYTES: u64 = (size_of::<Guard>()
    + 2 * size_of::<Entity>()
    + 2 * size_of::<(AssetsKey, BindingState)>()) as u64;

impl Proofs {
    pub(super) fn prune(
        &mut self,
        world: &mut World,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) {
        self.pages.retain(|&root, page| {
            if page.owns(world, root) {
                return true;
            }
            page.ticket.revoke();
            self.retired
                .push((page.ticket.clone(), std::mem::take(&mut page.entities)));
            false
        });
        while !budget.limit.is_zero()
            && let Some((ticket, entities)) = self.retired.last_mut()
        {
            if entities.is_empty() {
                self.retired.pop();
                continue;
            }
            if budget
                .run(|| {
                    let draw = entities.pop()?;
                    if world
                        .get::<Guard>(draw)
                        .is_some_and(|g| Arc::ptr_eq(&g.ticket, ticket))
                    {
                        world.entity_mut(draw).remove::<Guard>();
                    }
                    self.charged -= DRAW_BYTES;
                    Some(())
                })
                .is_none()
            {
                break;
            }
        }
    }

    pub(super) fn extract(
        &mut self,
        world: &mut World,
        owner: Owner,
        draws: &mut PlacementDraws,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        extracted: impl Fn(Entity) -> Option<AssetId<Mesh>>,
    ) {
        if budget.limit.is_zero() {
            return;
        }
        let ticket = draws.ray_watch.ticket();
        let page = self.pages.entry(draws.root).or_insert_with(|| Page {
            ticket: ticket.clone(),
            space: owner.space.into(),
            room: owner.room,
            id: owner.id,
            view: owner.view,
            layer: owner.layer,
            source: Arc::downgrade(owner.source),
            revision: owner.revision,
            crossing: world.resource::<Pilot>().crossings,
            entities: Vec::new(),
            mask_material: MaterialMatch::Empty,
            exact_lod0: true,
            bindings: HashMap::new(),
            complete: false,
        });
        if !Arc::ptr_eq(&page.ticket, &ticket)
            || !ticket.live()
            || !page.view_current(world, draws.root)
        {
            return;
        }
        while let Some(&(draw, expected_mesh, material)) = draws.assets.get(page.entities.len()) {
            if expected_mesh.is_some_and(|m| self.altered_meshes.contains(&m)) {
                return;
            }
            if self.charged.saturating_add(DRAW_BYTES) > self.geometry_bytes {
                return;
            }
            let mut add = || {
                let entity = world.get_entity(draw).ok()?;
                let identity = entity.get::<PlacementIdentity>()?;
                if identity.space.as_ref() != owner.space {
                    return None;
                }
                let index = world.resource::<SceneIndex>();
                let slot = *index.2.bases.get(&identity.record.base)?;
                let base = &index.0.render_bases()[slot];
                if !base.alpha.is_opaque() && self.masked_base != Some(slot) {
                    return None;
                }
                let texture = if let Some(id) = &base.base_color_texture {
                    let slot = *index.2.textures.get(id)?;
                    let tail = world
                        .get_resource::<crate::texture::TextureStream>()?
                        .confirmed_tail(slot);
                    Some(tail.map_or(Handle::<Image>::default().id(), |(image, _, _)| image))
                } else {
                    None
                };
                // Direct mesh-only pages have one original record per draw.
                let ordinal = page.entities.len();
                let authored = draws.mesh_placements.get(ordinal)?;
                if authored.draw != ordinal || !Arc::ptr_eq(&authored.record, &identity.record) {
                    return None;
                }
                let guard = Guard {
                    ticket: ticket.clone(),
                    record: identity.record.clone(),
                    page: draws.root,
                    layer: owner.layer,
                    mesh: expected_mesh?,
                    material,
                    texture,
                    identity_tick: entity.get_change_ticks::<PlacementIdentity>()?.changed,
                };
                if !guard.matches(entity, world.resource(), world.resource()) {
                    return None;
                }
                trace!(target:"mundus_viewer::rtgi::draw_ack",
                    "ray_rigid_extract page={:?} root={:?} draw={draw:?} mesh={:?} material={material:?} eye_member={:?} view_visible={:?} raster_mesh={:?} uncull={}",
                    owner.id, draws.root, guard.mesh,world.get::<VisibleEntities>(owner.view.camera).map(|v|v.get(TypeId::of::<Mesh3d>()).contains(&draw)),
                    entity.get::<ViewVisibility>().map(|v|v.get()), extracted(draw),entity.contains::<NoFrustumCulling>());
                let render_material = world.resource::<Assets<StandardMaterial>>().get(material)?;
                let [r, g, b] = base.color;
                let binding = BindingState {
                    alpha: base.alpha,
                    color: Color::srgb(r, g, b),
                    image: guard.texture,
                    render_method: render_material.opaque_render_method,
                    previous: None,
                };
                binding.matches(render_material).then_some(())?;
                page.bindings
                    .entry((guard.mesh, material))
                    .or_insert(binding);
                let lod0 = match &base.geometry {
                    BaseGeometry::Mesh { mesh } => world.resource::<MeshStream>().handle(mesh, 0),
                    _ => None,
                };
                page.exact_lod0 &= lod0 == Some(guard.mesh);
                if self.masked_base == Some(slot) {
                    if lod0 == Some(guard.mesh) {
                        page.mask_material.record(material);
                    } else {
                        page.mask_material = MaterialMatch::Ambiguous;
                    }
                }
                world.entity_mut(draw).insert(guard);
                page.entities.push(draw);
                self.charged += DRAW_BYTES;
                Some(())
            };
            // Charge unsuccessful reads (e.g. an unsupported caster) too.
            if budget.run(|| Some(add())).flatten().is_none() {
                return;
            }
        }
        // The immutable receipt becomes visible alongside the ready ticket.
        let _ = page.ticket.exact_lod0.set(page.exact_lod0);
        let _ = page.ticket.mask_material.set(page.mask_material);
        page.complete = true;
    }
}

pub(crate) fn install(app: &mut App, bytes: u64, masked_base: Option<usize>) {
    app.sub_app_mut(RenderApp)
        .insert_resource(Proofs {
            masked_base,
            pages: HashMap::new(),
            geometry_bytes: bytes,
            charged: 0,
            altered_meshes: BTreeSet::new(),
            retired: Vec::new(),
        })
        .add_systems(ExtractSchedule, changed_assets.before(super::gpu_readiness))
        .add_systems(ExtractSchedule, check_changes.after(super::gpu_readiness))
        .add_systems(Render, prepare.in_set(RenderSystems::PrepareMeshes));
}

fn changed_assets(
    mut meshes: Extract<MessageReader<AssetEvent<Mesh>>>,
    mut material_events: Extract<MessageReader<AssetEvent<StandardMaterial>>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    mut proofs: ResMut<Proofs>,
) {
    for event in meshes.read() {
        match *event {
            AssetEvent::Modified { id } => {
                let mut selected = false;
                for page in proofs.pages.values() {
                    if page.bindings.keys().any(|&(mesh, _)| mesh == id) {
                        page.ticket.revoke();
                        selected = true;
                    }
                }
                if selected {
                    proofs.altered_meshes.insert(id);
                }
            }
            AssetEvent::Removed { id } => {
                proofs.altered_meshes.remove(&id);
            }
            _ => {}
        }
    }
    for event in material_events.read() {
        if let AssetEvent::Modified { id } | AssetEvent::Removed { id } = *event {
            let material = materials.get(id);
            for page in proofs.pages.values() {
                if page.bindings.iter().any(|(&(_, material_id), binding)| {
                    material_id == id && material.is_none_or(|material| !binding.matches(material))
                }) {
                    page.ticket.revoke();
                }
            }
        }
    }
}

pub(crate) fn prepare(
    mut proofs: ResMut<Proofs>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    groups: Res<MaterialBindGroupAllocators>,
) {
    for page in proofs.pages.values_mut() {
        if !page.complete || !page.ticket.live() {
            continue;
        }
        let mut ready = true;
        for (&(mesh, material), binding) in &mut page.bindings {
            let current = (|| {
                let geometry = meshes.get(mesh)?;
                if geometry.has_morph_targets() || geometry.vertex_count == 0 {
                    return None;
                }
                let vertices = allocator.mesh_vertex_slice(&mesh)?;
                let indices = if geometry.indexed() {
                    let slice = allocator.mesh_index_slice(&mesh)?;
                    Some((slice.buffer.id(), slice.range))
                } else {
                    None
                };
                let material = materials.get(material.untyped())?;
                let expected_alpha = match binding.alpha {
                    BaseAlpha::Opaque {} => AlphaMode::Opaque,
                    BaseAlpha::Mask { cutoff } => AlphaMode::Mask(cutoff),
                    BaseAlpha::Blend { .. } => return None,
                };
                if material.properties.alpha_mode != expected_alpha {
                    return None;
                }
                groups
                    .get(&TypeId::of::<StandardMaterial>())?
                    .get(material.binding.group)?;
                Some(GpuBinding {
                    vertices: (vertices.buffer.id(), vertices.range),
                    indices,
                })
            })();
            if binding.previous.is_some() && binding.previous != current {
                page.ticket.revoke();
            }
            ready &= current.is_some();
            binding.previous = current;
        }
        if ready && page.ticket.accept() {
            trace!(target:"mundus_viewer::rtgi::draw_ack",
                "ray_rigid_gpu_ready space={} page={:?} room={:?} camera={:?} crossing={} revision={} draws={} prepared_pairs={}",
                page.space,page.id,page.room,page.view.camera,page.crossing,page.revision,page.entities.len(),page.bindings.len());
        }
    }
}

#[cfg(test)]
pub(crate) fn pending_acknowledgement(
    stream: &mut Stream,
    space: &str,
    id: mundus_world::PlacementPageId,
) -> impl FnOnce() -> bool + use<> {
    let page = stream
        .resident
        .get_mut(space)
        .unwrap()
        .pages
        .as_mut()
        .unwrap()
        .resident
        .get_mut(&id)
        .unwrap();
    let ticket = page.draws.ray_watch.ticket();
    assert!(ticket.live() && !ticket.ready());
    move || ticket.accept()
}

#[cfg(test)]
mod tests {
    use super::super::placement_page_tests::{cooked_viewer_material, until};
    use super::*;
    use bevy::ecs::world::CommandQueue;

    #[test]
    fn culled_cooked_mesh_receipt_rejects_late_results_and_live_binding_changes() {
        let (_scratch, mut app, space) = cooked_viewer_material("sculpture-west", Some("mosaic"));
        until(&mut app, |w| {
            w.query::<&PlacementIdentity>().iter(w).count() == 2
        });
        let world = app.world_mut();
        let data = world.resource::<SceneIndex>().0.clone();
        let slot = world.resource::<SceneIndex>().2.meshes["sculpture"];
        let vfs = world.resource::<Stream>().vfs.clone();
        let textures = crate::texture::TextureStream::new(
            vfs.clone(),
            &data.textures,
            default(),
            false,
            Duration::ZERO,
            None,
        )
        .unwrap();
        world.insert_resource(textures);
        let mut geometry = MeshStream::new(vfs, data, default(), Duration::ZERO, None).unwrap();
        geometry.publish_test_lod(&mut world.resource_mut::<Assets<Mesh>>(), slot, 0);
        let mut queue = CommandQueue::default();
        world.resource_scope(|w, mut s: Mut<Stream>| {
            s.bind_geometry(
                &mut geometry,
                &PlacementDemand::default(),
                None,
                &mut Commands::new(&mut queue, w),
            )
            .unwrap();
        });
        queue.apply(world);
        world.insert_resource(geometry);
        let room = &world.resource::<Stream>().resident[&space];
        let root = room.root;
        let layer = room.layer;
        let entry = room
            .pages
            .as_ref()
            .unwrap()
            .resident
            .first_key_value()
            .unwrap();
        let id = *entry.0;
        let page_root = entry.1.draws.root;
        let (draw, Some(_), material) = entry.1.draws.assets[0] else {
            panic!("cooked mesh unbound")
        };
        let mut visible = VisibleEntities::default();
        visible.get_mut(TypeId::of::<Mesh3d>()).push(root);
        let eye = world
            .spawn((
                crate::render::MainEye,
                RenderLayers::layer(layer).with(0),
                visible,
            ))
            .id();
        let view = RoomView {
            camera: eye,
            shadows: false,
        };
        for e in [root, page_root, draw] {
            let local = *world.get::<Transform>(e).unwrap();
            world.entity_mut(e).insert((
                Visibility::Inherited,
                GlobalTransform::from(local),
                InheritedVisibility::VISIBLE,
                ViewVisibility::HIDDEN,
            ));
        }
        world.init_resource::<Messages<AssetEvent<Mesh>>>();
        world.init_resource::<Messages<AssetEvent<StandardMaterial>>>();
        let mut main = MainWorld::default();
        std::mem::swap(&mut *main, world);
        let mut render = World::new();
        render.insert_resource(main);
        render.insert_resource(Proofs {
            masked_base: None,
            pages: default(),
            geometry_bytes: 1 << 20,
            charged: 0,
            altered_meshes: default(),
            retired: default(),
        });
        let mut schedule = Schedule::new(ExtractSchedule);
        schedule.add_systems((changed_assets, check_changes).chain());
        render.add_schedule(schedule);
        let register = |render: &mut World| {
            let set = RayPageSet::default();
            let mut budget = FrameBudget::new(Duration::from_secs(1), Instant::now);
            let ticket = render.resource_scope(|r, mut proofs: Mut<Proofs>| {
                let mut w = r.resource_mut::<MainWorld>();
                proofs.prune(&mut w, &mut budget);
                w.resource_scope(|w, mut stream: Mut<Stream>| {
                    let room = stream.resident.get_mut(&space).unwrap();
                    let pages = room.pages.as_mut().unwrap();
                    let p = pages.resident.get_mut(&id).unwrap();
                    p.preparation = Preparation::Ready(view);
                    let revision = room.revision;
                    assert!(stream.watch_ray_page(&space, root, id, &set, None).is_none());
                    let pages = stream
                        .resident
                        .get_mut(&space)
                        .unwrap()
                        .pages
                        .as_mut()
                        .unwrap();
                    let source = pages.packed_source().unwrap().clone();
                    let p = pages.resident.get_mut(&id).unwrap();
                    proofs.extract(
                        w,
                        Owner {
                            space: &space,
                            room: root,
                            layer,
                            view,
                            id,
                            source: &source,
                            revision,
                        },
                        &mut p.draws,
                        &mut budget,
                        |_| None,
                    );
                    let ticket = p.draws.ray_watch.ticket();
                    let inspected = &proofs.pages[&page_root];
                    assert!(inspected.complete, "view_current={} live={} scanned={} expected={} tier={:?} raster={:?} material={:?} local={:?} global={:?} visibility={:?} inherited={:?}",
                        inspected.view_current(w, page_root), ticket.live(), inspected.entities.len(), p.draws.assets.len(),p.draws.assets[0].1,
                        w.get::<Mesh3d>(draw).map(|m|m.id()),w.resource::<Assets<StandardMaterial>>().get(material).map(|m|(m.base_color,m.base_color_texture.as_ref().map(Handle::id))),
                        w.get::<Transform>(draw),w.get::<GlobalTransform>(draw),w.get::<Visibility>(draw),w.get::<InheritedVisibility>(draw));
                    assert!(w.get::<Guard>(draw).is_some());
                    assert!(!w.get::<ViewVisibility>(draw).unwrap().get());
                    assert_eq!(
                        w.get::<VisibleEntities>(eye)
                            .unwrap()
                            .get(TypeId::of::<Mesh3d>()),
                        &[root]
                    );
                    ticket
                })
            });
            (set, ticket)
        };

        let (set, pending) = register(&mut render);
        render
            .resource_mut::<MainWorld>()
            .entity_mut(draw)
            .insert(RenderLayers::layer(7));
        render.run_schedule(ExtractSchedule);
        assert!(!pending.accept(), "late positive after layer change");
        assert!(
            set.current(),
            "a pending page never owned the preceding admitted prefix"
        );
        render
            .resource_mut::<MainWorld>()
            .entity_mut(draw)
            .insert(RenderLayers::layer(layer));
        let (set, accepted) = register(&mut render);
        assert!(accepted.accept());
        let surface_map = Assets::<Image>::default().add(Image::default());
        {
            let mut w = render.resource_mut::<MainWorld>();
            {
                let mut assets = w.resource_mut::<Assets<StandardMaterial>>();
                let mut mat = assets.get_mut(material).unwrap();
                mat.normal_map_texture = Some(surface_map.clone());
                mat.metallic_roughness_texture = Some(surface_map);
                mat.metallic = 1.0;
                mat.perceptual_roughness = 1.0;
            }
            w.write_message(AssetEvent::<StandardMaterial>::Modified { id: material });
        }
        render.run_schedule(ExtractSchedule);
        assert!(
            set.current() && accepted.ready(),
            "surface maps leave raster coverage unchanged"
        );
        let old_texture = render
            .resource::<MainWorld>()
            .resource::<Assets<StandardMaterial>>()
            .get(material)
            .unwrap()
            .base_color_texture
            .clone()
            .unwrap();
        let alternate = Assets::<Image>::default().add(Image::default());
        {
            let mut w = render.resource_mut::<MainWorld>();
            let mut assets = w.resource_mut::<Assets<StandardMaterial>>();
            assets.get_mut(material).unwrap().base_color_texture = Some(alternate);
            w.write_message(AssetEvent::<StandardMaterial>::Modified { id: material });
        }
        render.run_schedule(ExtractSchedule);
        assert!(
            !set.current() && !accepted.accept(),
            "same material handle, changed texture"
        );
        render
            .resource_mut::<MainWorld>()
            .resource_mut::<Assets<StandardMaterial>>()
            .get_mut(material)
            .unwrap()
            .base_color_texture = Some(old_texture);
        for mutation in [
            "transform",
            "hidden",
            "caster_disabled",
            "skin/instances",
            "portal",
            "despawn",
        ] {
            let (set, ticket) = register(&mut render);
            assert!(ticket.accept());
            let mut w = render.resource_mut::<MainWorld>();
            let local = *w.get::<Transform>(draw).unwrap();
            match mutation {
                "transform" => w
                    .get_mut::<GlobalTransform>(draw)
                    .unwrap()
                    .clone_from(&GlobalTransform::from_translation(Vec3::Y)),
                "hidden" => {
                    *w.get_mut::<InheritedVisibility>(draw).unwrap() = InheritedVisibility::HIDDEN
                }
                "caster_disabled" => {
                    w.entity_mut(draw).insert(NotShadowCaster);
                }
                "skin/instances" => {
                    w.entity_mut(draw).insert(
                        StaticMeshInstances::new(Arc::from([bevy::math::Affine3A::IDENTITY]))
                            .unwrap(),
                    );
                }
                "portal" => w.resource_mut::<Pilot>().crossings += 1,
                "despawn" => {
                    w.despawn(draw);
                }
                _ => unreachable!(),
            }
            render.run_schedule(ExtractSchedule);
            render.resource_scope(|r, mut proofs: Mut<Proofs>| {
                proofs.prune(
                    &mut r.resource_mut::<MainWorld>(),
                    &mut FrameBudget::new(Duration::from_secs(1), Instant::now),
                )
            });
            assert!(
                !set.current() && !ticket.accept(),
                "{mutation} left a consumable ticket"
            );
            if mutation != "despawn" {
                render
                    .resource_mut::<MainWorld>()
                    .entity_mut(draw)
                    .remove::<(StaticMeshInstances, NotShadowCaster)>()
                    .insert((GlobalTransform::from(local), InheritedVisibility::VISIBLE));
            }
        }
    }
}
