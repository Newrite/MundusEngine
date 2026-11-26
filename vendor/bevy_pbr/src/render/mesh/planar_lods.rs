use super::*;
use bevy_asset::UntypedAssetId;
use bevy_math::{Affine3A, Mat4, UVec2, Vec4Swizzles};
use bevy_render::RenderApp;
use bevy_render::sync_world::{MainEntity, MainEntityHashMap};
use std::sync::Weak;

#[derive(Clone)]
pub(crate) struct PlanarChoice {
    pub source: AssetId<Mesh>,
    pub target: AssetId<Mesh>,
    pub levels: (usize, usize),
    pub(super) material: AssetId<crate::StandardMaterial>,
    poses: Option<Weak<[Affine3A]>>,
}

/// A ready authored mesh alternative for the direct main-eye static draw.
#[derive(Component, Clone, bevy_render::extract_component::ExtractComponent)]
#[extract_app(RenderApp)]
pub struct MainViewMeshLod(pub(super) PlanarChoice);

impl MainViewMeshLod {
    pub fn new(
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        material: AssetId<crate::StandardMaterial>,
        poses: Weak<[Affine3A]>,
    ) -> Self {
        Self(PlanarChoice {
            source,
            target,
            levels: (0, 0),
            material,
            poses: Some(poses),
        })
    }

    pub fn for_singleton(
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        material: AssetId<crate::StandardMaterial>,
    ) -> Self {
        Self(PlanarChoice {
            source,
            target,
            levels: (0, 0),
            material,
            poses: None,
        })
    }

    pub(super) fn singleton_current(
        &self,
        source: AssetId<Mesh>,
        material: Option<UntypedAssetId>,
    ) -> bool {
        self.0.poses.is_none()
            && self.0.source == source
            && material == Some(self.0.material.untyped())
    }
}

/// Keep this rigid entity's ordinary main-eye draw separate for a mesh LOD
/// override. Secondary views retain their own stock batching.
#[derive(Component)]
pub struct MainViewSingletonLod;

/// Mark only the game's main color view, never a shadow or secondary eye.
#[derive(Component, Clone, Copy, bevy_render::extract_component::ExtractComponent)]
#[extract_app(RenderApp)]
pub struct MainViewMeshLodCamera;

#[derive(Resource, Default)]
pub(super) struct MainViewLodChanges(pub MainEntityHashSet);

pub fn install_main_view_mesh_lods(app: &mut bevy_app::App) {
    use bevy_render::{
        ExtractSchedule, extract_component::ExtractComponentPlugin,
        sync_component::SyncComponentPlugin,
    };
    app.add_plugins((
        SyncComponentPlugin::<MainViewMeshLod>::default(),
        ExtractComponentPlugin::<MainViewMeshLodCamera>::default(),
    ));
    app.sub_app_mut(RenderApp)
        .init_resource::<MainViewLodChanges>()
        .add_systems(ExtractSchedule, extract_changed_main_lods);
}

fn extract_changed_main_lods(
    mut commands: Commands,
    mut changes: ResMut<MainViewLodChanges>,
    mut removed: Extract<RemovedComponents<MainViewMeshLod>>,
    choices: Extract<
        Query<
            (Entity, bevy_render::sync_world::RenderEntity, &MainViewMeshLod),
            Or<(
                Changed<MainViewMeshLod>,
                Changed<bevy_render::sync_world::RenderEntity>,
            )>,
        >,
    >,
) {
    changes.0.clear();
    changes.0.extend(removed.read().map(MainEntity::from));
    for (main, entity, choice) in &choices {
        changes.0.insert(main.into());
        commands.entity(entity).insert(choice.clone());
    }
}

/// Current cook-authorized alternatives for a single reflected eye. These weak
/// identities do not admit or retain a mesh allocation.
#[derive(Default, Resource)]
pub struct PlanarMeshLods {
    owner: Option<(crate::PlanarWaterLink, Mat4, Mat4, UVec2)>,
    pub(super) choices: MainEntityHashMap<PlanarChoice>,
    covers: HashMap<(Option<StaticMeshCutScope>,bool), StaticMeshPrimaryPacket>,
    next_covers: HashMap<(Option<StaticMeshCutScope>,bool), StaticMeshPrimaryPacket>,
    covered: MainEntityHashSet,
    standby: MainEntityHashMap<PlanarChoice>,
}

impl PlanarMeshLods {
    /// Withdraw all nominations when the view or its physical target disappears.
    pub fn clear(&mut self) {
        self.owner = None;
        self.covers.clear();
        self.covered.clear();
        self.choices.clear();
        self.standby.clear();
    }

    /// Start a new set for these exact producer coordinates and viewport.
    pub fn begin(
        &mut self,
        link: crate::PlanarWaterLink,
        world_from_view: Mat4,
        clip_from_view: Mat4,
        extent: UVec2,
    ) {
        self.choices.clear();
        self.standby.clear();
        self.owner = Some((link, world_from_view, clip_from_view, extent));
    }

    pub fn len(&self) -> usize {
        self.choices.len() + self.standby.len()
    }

    pub fn is_empty(&self) -> bool {
        self.choices.is_empty() && self.standby.is_empty()
    }

    pub fn insert(
        &mut self,
        entity: Entity,
        source: AssetId<Mesh>,
        material: AssetId<crate::StandardMaterial>,
        target: AssetId<Mesh>,
        from: usize,
        to: usize,
        poses: Weak<[Affine3A]>,
    ) {
        if from != to && source != target {
            let id = entity.into();
            let nominations = if self.covered.contains(&id) {
                &mut self.standby
            } else {
                &mut self.choices
            };
            nominations.insert(
                id,
                PlanarChoice {
                    source,
                    target,
                    levels: (from, to),
                    material,
                    poses: Some(poses),
                },
            );
        }
    }

    // Move only covered keys on a frontier change. Every normal Prepare iteration
    // then traverses just the residual set. A viewport/LOD rebuild still supplies
    // current standby nominations, which are restored before any stock fallback.
    pub(super) fn set_covers<'a>(
        &mut self,
        next: impl Iterator<Item = &'a StaticMeshPrimaryPacket>,
    ) -> usize {
        let covers = &mut self.covers;
        let staged = &mut self.next_covers;
        staged.extend(next.map(|p| (p.planar_coverage_key(), p.clone())));
        let mut visits = 0;
        covers.retain(|key, old| {
            if staged.get(key).is_some_and(|p| p.same_source(old)) {
                staged.remove(key);
                return true;
            }
            for id in old.source_ids() {
                self.covered.remove(id);
                if let Some(c) = self.standby.remove(id) {
                    self.choices.insert(*id, c);
                }
                visits += 1;
            }
            false
        });
        for (&key, p) in staged.iter() {
            for id in p.source_ids() {
                self.covered.insert(*id);
                if let Some(c) = self.choices.remove(id) {
                    self.standby.insert(*id, c);
                }
                visits += 1;
            }
            covers.insert(key, p.clone());
        }
        staged.clear();
        visits
    }

    pub(super) fn held_count(&self) -> usize { self.standby.len() }

    pub(crate) fn matches(&self, view: &ExtractedView, link: crate::PlanarWaterLink) -> bool {
        view.retained_view_entity.main_entity.id() == link.mirror
            && view.viewport.xy() == UVec2::ZERO
            && self.owner
                == Some((
                    link,
                    view.world_from_view.to_matrix(),
                    view.clip_from_view,
                    view.viewport.zw(),
                ))
    }
}

impl PlanarChoice {
    pub(super) fn current(
        &self,
        entity: MainEntity,
        source: AssetId<Mesh>,
        models: &StaticMeshInstanceBuffers,
    ) -> bool {
        self.source == source
            && models.depth_source(entity).is_some_and(|model| {
                model.mesh == source
                    && model.material == self.material
                    && self
                        .poses
                        .as_ref()
                        .is_some_and(|poses| models.matches_cooked_poses(entity, poses))
            })
    }

    pub(super) fn source_index_count(
        &self,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> Option<u32> {
        self.checked_target(meshes, allocator, |source, target| {
            if self.levels.1 > self.levels.0 {
                target < source
            } else {
                target > source
            }
        })
        .map(|(_, source)| source)
    }

    pub(super) fn compatible_target<'a>(
        &self,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
    ) -> Option<(ShadowDrawGeometry<'a>, u32)> {
        self.checked_target(meshes, allocator, |_, _| true)
    }

    fn checked_target<'a>(
        &self,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
        allow_counts: impl FnOnce(u32, u32) -> bool,
    ) -> Option<(ShadowDrawGeometry<'a>, u32)> {
        let source = ShadowDrawGeometry::get(self.source, meshes, allocator)?;
        let target = ShadowDrawGeometry::get(self.target, meshes, allocator)?;
        let source_count = indexed_count(&source)?;
        let target_count = indexed_count(&target)?;
        (allow_counts(source_count, target_count)
            && shadow_lods::compatible_static_layout(source.mesh, target.mesh))
        .then_some((target, source_count))
    }
}

/// Resolve both static allocations before any reflected pass draws. Static
/// instance rows bind the vertex span at base zero.
fn indexed_count(geometry: &ShadowDrawGeometry<'_>) -> Option<u32> {
    let mesh = geometry.mesh;
    let index = geometry.index.as_ref()?;
    let RenderMeshBufferInfo::Indexed {
        count,
        index_format,
    } = mesh.buffer_info
    else {
        return None;
    };
    let stride = mesh.layout.0.layout().array_stride;
    let width = match index_format {
        IndexFormat::Uint16 => 2,
        IndexFormat::Uint32 => 4,
    };
    let vertex_end = geometry.vertex.range.start.checked_add(mesh.vertex_count)?;
    let index_end = index.range.start.checked_add(count)?;
    (count != 0
        && mesh.vertex_count != 0
        && stride != 0
        && vertex_end <= geometry.vertex.range.end
        && index_end <= index.range.end
        && u64::from(vertex_end).checked_mul(stride)? <= geometry.vertex.buffer.size()
        && u64::from(index_end) * width <= index.buffer.size())
    .then_some(count)
}

#[cfg(test)]
#[test]
fn main_singleton_alternate_requires_the_exact_source_and_material() {
    let assets = bevy_asset::Assets::<Mesh>::default();
    let source = assets.reserve_handle().id();
    let target = assets.reserve_handle().id();
    let material = AssetId::<crate::StandardMaterial>::default();
    let singleton = MainViewMeshLod::for_singleton(source, target, material);
    assert!(singleton.singleton_current(source, Some(material.untyped())));
    assert!(!singleton.singleton_current(source, None));
    assert!(!singleton.singleton_current(target, Some(material.untyped())));
    assert!(!singleton.singleton_current(source, Some(source.untyped())));
    let poses: Arc<[Affine3A]> = Arc::from([Affine3A::IDENTITY]);
    let batch = MainViewMeshLod::new(source, target, material, Arc::downgrade(&poses));
    assert!(!batch.singleton_current(source, Some(material.untyped())));
}

#[cfg(test)]
#[test]
fn steady_mirror_prepares_residual_nominations_and_restores_the_current_target() {
    use core::num::NonZeroU64;
    let mut world = World::new();
    let [source, other, alias] = core::array::from_fn(|_| world.spawn_empty().id());
    let packet = StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [source.into()], [alias.into()]).unwrap();
    let mut lods = PlanarMeshLods::default();
    let mesh = AssetId::<Mesh>::default();
    let variant = |n| AssetId::<Mesh>::Uuid { uuid: bevy_asset::uuid::Uuid::from_u128(n) };
    let poses: Arc<[Affine3A]> = Arc::from([Affine3A::IDENTITY]);
    let add = |lods: &mut PlanarMeshLods, entity, target| {
        lods.insert(entity, mesh, default(), target, 0, 1, Arc::downgrade(&poses));
    };
    add(&mut lods, source, variant(1));
    add(&mut lods, other, variant(1));
    assert_eq!(lods.set_covers(Some(&packet).into_iter()), 1);
    assert_eq!(lods.set_covers(Some(&packet).into_iter()), 0);
    assert_eq!(lods.choices.len(), 1);
    assert!(lods.choices.contains_key(&MainEntity::from(other)));
    lods.begin(crate::PlanarWaterLink {
        eye: other, mirror: alias, eye_target: crate::WaterEyeTarget::Window(other),
        mirror_target: default(), plane_height: 0., revision: 1
    }, Mat4::IDENTITY, Mat4::IDENTITY, UVec2::ONE);
    add(&mut lods, source, variant(2));
    assert_eq!(lods.held_count(), 1);
    assert_eq!(lods.set_covers(None.into_iter()), 1);
    assert_eq!(lods.choices[&MainEntity::from(source)].target, variant(2));
}
