//! Color representatives borrowing rows from a hidden stock PBR storage owner.
use super::*;
use bevy_camera::visibility::Visibility;
use bevy_render::material_bind_groups::MaterialBindGroupAllocators;
use bevy_render::sync_world::RenderEntity;
use core::ops::Range;
use core::sync::atomic::AtomicBool;

/// One direct-camera stock PBR draw borrowing a contiguous part of a hidden
/// immutable model group. The representative needs its own tight local AABB,
/// the owner's mesh, standard material, transform, flags and tag. Supply one
/// selected representative per disjoint span. Despawn it to release ownership.
/// Removing just its range withdraws the draw until a new selection is supplied.
#[derive(Component)]
#[require(RangeRepresentative, NoAutoAabb, NoAutomaticBatching, NotShadowCaster)]
pub struct StaticMeshInstanceRange {
    owner: Entity,
    eye: Entity,
    mesh: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    poses: Weak<[Affine3A]>,
    rows: Range<u32>,
    partition: Option<Arc<Partition>>,
    canonical: Option<StaticMeshCanonicalRows>,
}

impl StaticMeshInstanceRange {
    pub(super) fn storage_owner(&self) -> Entity { self.owner }
    /// Canonical coverage recorded by the same gather that staged this model.
    pub fn canonical_rows(&self) -> Option<&StaticMeshCanonicalRows> {
        self.canonical.as_ref()
    }
    /// Ordered poses from the storage publication that authored this range.
    pub fn pose_lifetime(&self) -> &Weak<[Affine3A]> {
        &self.poses
    }
    /// Relative indices within the owner's poses, independent of page packing.
    pub fn new(
        owner: Entity,
        eye: Entity,
        storage: &StaticMeshInstances,
        mesh: AssetId<Mesh>,
        material: AssetId<StandardMaterial>,
        rows: Range<u32>,
    ) -> Option<Self> {
        absolute_range(&storage.instance_range(), &rows)?;
        Some(Self {
            owner,
            eye,
            mesh,
            material,
            poses: storage.pose_lifetime(),
            rows,
            partition: None,
            canonical: None,
        })
    }

    /// Attach the canonical row order recorded in the same gather operation
    /// that built this model range. Every absolute row must be accounted for.
    pub fn with_canonical_rows(mut self, rows:StaticMeshCanonicalRows)->Option<Self>{
        if rows.row_count()!=self.rows.end-self.rows.start{return None}
        self.canonical=Some(rows);Some(self)
    }
    /// Borrow the same physical owner and partition for a different direct eye.
    /// Publish the returned representative in that eye's own visibility/phase transaction.
    pub fn for_eye(&self, eye: Entity) -> Self {
        Self {
            owner: self.owner,
            eye,
            mesh: self.mesh,
            material: self.material,
            poses: self.poses.clone(),
            rows: self.rows.clone(),
            partition: self.partition.clone(),
            canonical:self.canonical.clone(),
        }
    }
    /// Makes this representative eligible for a packet-wide parent/children choice.
    /// Child rows are relative to this representative. Empty child spans are explicit.
    pub fn with_children(mut self, children: [Range<u32>; 4]) -> Option<Self> {
        let mut end = 0;
        for range in &children {
            if range.start != end || range.end < range.start {
                return None;
            }
            end = range.end;
        }
        if end != self.rows.end - self.rows.start {
            return None;
        }
        self.partition = Some(Arc::new(Partition {
            children,
            written: AtomicU64::new(0),
            writes: AtomicU64::new(0),
        }));
        Some(self)
    }

    /// The only published frontier for this representative is its full range.
    /// Use with a packet whose Children frontier has no representatives.
    pub fn with_parent_only(mut self) -> Self {
        let end = self.rows.end - self.rows.start;
        self.partition = Some(Arc::new(Partition {
            children: [0..end, end..end, end..end, end..end],
            written: AtomicU64::new(0),
            writes: AtomicU64::new(0),
        }));
        self
    }
}

#[derive(Component, Default)]
pub(in crate::render::mesh) struct RangeRepresentative;

fn absolute_range(owner: &Range<u32>, rows: &Range<u32>) -> Option<Range<u32>> {
    let start = owner.start.checked_add(rows.start)?;
    let end = owner.start.checked_add(rows.end)?;
    (start < end && end <= owner.end).then_some(start..end)
}

/// One immutable choice for all passes of a direct camera's representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaticMeshRangeFrontier {
    Parent,
    Children,
}

pub(super) struct Partition {
    children: [Range<u32>; 4],
    pub(super) written: AtomicU64,
    pub(super) writes: AtomicU64,
}

struct FramePartition {
    source: Arc<Partition>,
    choice: Option<StaticMeshRangeFrontier>,
    phase_draws: [core::sync::atomic::AtomicU32; 6],
    phase_mask: [core::sync::atomic::AtomicU32; 6],
    phase_indices: [AtomicU64; 6],
}

/// Each phase counts only emitted direct indexed commands. Bits 0-3 identify
/// the actual child ranges; bit 4 identifies the parent.
#[derive(Clone, Copy, Debug)]
pub struct StaticMeshRangeReceipt {
    pub draws: [u32; 6],
    pub masks: [u32; 6],
    pub index_references: [u64; 6],
    pub model_buffer: BufferId,
    pub model_writes: u64,
    pub model_bytes_written: u64,
}

pub(super) struct Candidate {
    pub(super) owner: MainEntity,
    pub(super) eye: Entity,
    pub(super) source: Source,
    rows: Range<u32>,
    pub(super) ready: Option<Range<u32>>,
    submitted_color: AtomicBool,
    partition: Option<FramePartition>,
    pub(super) canonical:Option<StaticMeshCanonicalRows>,
}

impl Candidate {
    pub(super) fn partition_rows(&self) -> Option<[Range<u32>; 4]> {
        let parent = self.ready.as_ref()?;
        let relative = &self.partition.as_ref()?.source.children;
        Some(core::array::from_fn(|i| parent.start + relative[i].start .. parent.start + relative[i].end))
    }
    pub(super) fn is_partition(&self) -> bool { self.partition.is_some() }

    pub(super) fn admitted(&self) -> bool {
        self.partition.as_ref().is_none_or(|p| p.choice.is_some())
    }
}

impl StaticMeshInstanceBuffers {
    pub(in crate::render::mesh) fn is_range(&self, entity: MainEntity) -> bool {
        self.ranges.contains_key(&entity)
    }

    pub(in crate::render::mesh) fn record_range_draw<P: PhaseItem>(&self, entity: MainEntity) {
        if !self.ranges.is_empty()
            && let Some(Some(candidate)) = self.ranges.get(&entity)
            && matches!(stock_planar_lods::static_color_phase::<P>(), Some(2..=5))
        {
            candidate.submitted_color.store(true, Ordering::Relaxed);
        }
    }

    /// Authorize a single frontier after checking every expected representative
    /// of this packet and eye. Extraction starts each frame withdrawn.
    pub fn publish_range_frontier(
        &mut self,
        eye: Entity,
        members: &[MainEntity],
        frontier: StaticMeshRangeFrontier,
    ) -> bool {
        if self.reserves_primary_ranges(eye, members) { return false; }
        self.set_range_frontier(eye, members, frontier)
    }

    pub(super) fn set_range_frontier(
        &mut self,
        eye: Entity,
        members: &[MainEntity],
        frontier: StaticMeshRangeFrontier,
    ) -> bool {
        if members.is_empty()
            || !members.iter().all(|entity| {
                self.ranges
                    .get(entity)
                    .and_then(Option::as_ref)
                    .is_some_and(|c| c.eye == eye && c.partition.is_some() && c.ready.is_some())
            })
        {
            return false;
        }
        for entity in members {
            let candidate = self.ranges.get_mut(entity).unwrap().as_mut().unwrap();
            candidate.partition.as_mut().unwrap().choice = Some(frontier);
        }
        true
    }

    pub(in crate::render::mesh) fn partition_draws(
        &self,
        entity: MainEntity,
    ) -> Option<(StaticMeshRangeFrontier, &[Range<u32>; 4])> {
        let partition = self.ranges.get(&entity)?.as_ref()?.partition.as_ref()?;
        Some((partition.choice?, &partition.source.children))
    }

    pub(in crate::render::mesh) fn record_partition_draw<P: PhaseItem>(
        &self,
        entity: MainEntity,
        bit: u32,
        instances: u32,
        indices: u32,
    ) {
        let Some(phase) = stock_planar_lods::static_color_phase::<P>() else {
            return;
        };
        let partition = self.ranges[&entity]
            .as_ref()
            .unwrap()
            .partition
            .as_ref()
            .unwrap();
        partition.phase_draws[phase].fetch_add(1, Ordering::Relaxed);
        partition.phase_mask[phase].fetch_or(1 << bit, Ordering::Relaxed);
        partition.phase_indices[phase]
            .fetch_add(u64::from(indices) * u64::from(instances), Ordering::Relaxed);
        self.record_range_draw::<P>(entity);
    }

    pub fn partition_receipt(
        &self,
        entity: MainEntity,
        eye: Entity,
    ) -> Option<StaticMeshRangeReceipt> {
        let candidate = self.ranges.get(&entity)?.as_ref()?;
        let partition = candidate.partition.as_ref()?;
        if candidate.eye != eye || partition.choice.is_none() {
            return None;
        }
        let group = self.groups.get(&candidate.owner)?;
        Some(StaticMeshRangeReceipt {
            draws: core::array::from_fn(|i| partition.phase_draws[i].load(Ordering::Relaxed)),
            masks: core::array::from_fn(|i| partition.phase_mask[i].load(Ordering::Relaxed)),
            index_references: core::array::from_fn(|i| {
                partition.phase_indices[i].load(Ordering::Relaxed)
            }),
            model_buffer: self.pages.get(&group.page)?.buffer.as_ref()?.id(),
            model_writes: partition.source.writes.load(Ordering::Relaxed),
            model_bytes_written: partition.source.written.load(Ordering::Relaxed),
        })
    }

    /// Physical writer identity is available for a completely prepared incoming
    /// group before it has emitted its first draw.
    pub(super) fn range_model_binding(&self,id:MainEntity,eye:Entity)->Option<(BufferId,u64,u64)> {
        let c=self.ranges.get(&id)?.as_ref()?;
        if c.eye!=eye || c.ready.is_none() {return None;}
        let p=&c.partition.as_ref()?.source;
        let g=self.groups.get(&c.owner)?;
        Some((self.pages.get(&g.page)?.buffer.as_ref()?.id(),p.writes.load(Ordering::Relaxed),p.written.load(Ordering::Relaxed)))
    }

    /// A successful indexed forward or deferred draw in the current render frame.
    pub fn submitted_color_range(&self, entity: MainEntity, eye: Entity) -> Option<Range<u32>> {
        let candidate = self.ranges.get(&entity)?.as_ref()?;
        if candidate.eye != eye || !candidate.submitted_color.load(Ordering::Relaxed) {
            return None;
        }
        candidate.ready.clone()
    }

    /// Current physical model range for a representative and its render-world eye.
    /// Available after PrepareStaticMeshInstances; the actual stock pass also
    /// needs its normal pipeline/mesh/view bindings and a direct phase item.
    pub fn prepared_instance_range(&self, entity: MainEntity, eye: Entity) -> Option<Range<u32>> {
        let candidate = self.ranges.get(&entity)?.as_ref()?;
        (candidate.eye == eye)
            .then(|| candidate.ready.clone())
            .flatten()
    }

    /// Current physical binding for an exact stock model owner. A hidden owner
    /// can upload rows while its representatives are outside the view's phases.
    /// This does not attest a representative's phase membership or a draw.
    pub fn prepared_model_binding(
        &self,
        owner: MainEntity,
        mesh: AssetId<Mesh>,
        material: AssetId<StandardMaterial>,
    ) -> Option<(Range<u32>, BufferId, u64)> {
        let group = self.groups.get(&owner)?;
        if group.source.mesh != Some(mesh)
            || group.source.material != Some(material)
            || group.source.model.transform != Affine3A::IDENTITY
        {
            return None;
        }
        group.prepared.as_ref().ok()?;
        let buffer = self.pages.get(&group.page)?.buffer.as_ref()?;
        Some((group.range.clone(), buffer.id(), buffer.size()))
    }
}

// The extraction runs after the previous render schedule has submitted its
// commands. A retired buffer stays charged until the queue has drained every
// earlier reader, even if its former PageKey is reused by the next generation.
#[derive(Default)]
pub(super) struct RetiredPages(Vec<(Buffer, Arc<AtomicBool>)>);

impl RetiredPages {
    pub(super) fn enqueue(&mut self, buffer: Option<Buffer>, queue: &RenderQueue) {
        if let Some(buffer) = buffer {
            let done = Arc::new(AtomicBool::new(false));
            let fence = done.clone();
            queue.on_submitted_work_done(move || fence.store(true, Ordering::Release));
            self.0.push((buffer, done));
        }
    }

    pub(super) fn collect(&mut self, bytes: &AtomicU64) {
        self.0.retain(|(buffer, done)| {
            if done.load(Ordering::Acquire) {
                let owned_bytes = buffer.size();
                bytes.fetch_sub(owned_bytes, Ordering::Relaxed);
                tracing::debug!(
                    target: "mundus_static_pages",
                    event = "retire_release",
                    page = ?buffer.id(),
                    owned_bytes,
                );
                false
            } else {
                true
            }
        });
    }
}

type Supported = (
    Without<NoCpuCulling>,
    Without<SkinnedMesh>,
    Without<Lightmap>,
    Without<VisibilityRange>,
);

pub(in crate::render::mesh) fn extract_ranges(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    representatives: Extract<
        Query<(Entity, Option<&StaticMeshInstanceRange>), With<RangeRepresentative>>,
    >,
    sources: Extract<
        Query<
            (
                &Mesh3d,
                &MeshMaterial3d<StandardMaterial>,
                &GlobalTransform,
                Has<NotShadowReceiver>,
                Has<TransmittedShadowReceiver>,
                Option<&MeshTag>,
                &Aabb,
            ),
            (
                Supported,
                With<NoAutoAabb>,
                With<NoAutomaticBatching>,
                With<NotShadowCaster>,
                Without<StaticMeshInstances>,
            ),
        >,
    >,
    owners: Extract<
        Query<
            &Visibility,
            (
                Supported,
                With<StaticMeshInstances>,
                Without<RangeRepresentative>,
            ),
        >,
    >,
    eyes: Extract<Query<(RenderEntity, &Camera), With<NoIndirectDrawing>>>,
) {
    buffers.ranges.clear();
    buffers.partition_writes.clear();
    for (entity, selection) in &representatives {
        if let Some(selected) = selection
            && let Some(partition) = &selected.partition
        {
            buffers
                .partition_writes
                .insert(selected.owner.into(), partition.clone());
        }
        let candidate = selection.and_then(|selection| {
            if *owners.get(selection.owner).ok()? != Visibility::Hidden {
                return None;
            }
            let (eye, camera) = eyes.get(selection.eye).ok()?;
            if !camera.is_active {
                return None;
            }
            let (mesh, material, transform, no_shadow, transmitted, tag, aabb) =
                sources.get(entity).ok()?;
            if mesh.id() != selection.mesh
                || material.id() != selection.material
                || transform.affine() != Affine3A::IDENTITY
                || !aabb.center.is_finite()
                || !aabb.half_extents.is_finite()
                || aabb.half_extents.min_element() < 0.0
            {
                return None;
            }
            let source = Source {
                mesh: Some(mesh.id()),
                material: Some(material.id()),
                model: ModelProperties {
                    transform: transform.affine(),
                    flags: MeshFlags::from_components(
                        transform,
                        None,
                        None,
                        false,
                        no_shadow,
                        transmitted,
                    )
                    .bits(),
                    tag: tag.map(|tag| tag.value),
                },
            };
            let owner = MainEntity::from(selection.owner);
            let group = buffers.groups.get(&owner)?;
            if source != group.source
                || !std::ptr::eq(Arc::as_ptr(&group.poses), selection.poses.as_ptr())
            {
                return None;
            }
            Some(Candidate {
                owner,
                eye,
                source,
                rows: selection.rows.clone(),
                ready: None,
                submitted_color: AtomicBool::new(false),
                canonical:selection.canonical.clone(),
                partition: selection.partition.clone().map(|source| FramePartition {
                    source,
                    choice: None,
                    phase_draws: Default::default(),
                    phase_mask: Default::default(),
                    phase_indices: Default::default(),
                }),
            })
        });
        buffers.ranges.insert(entity.into(), candidate);
    }
}

pub(in crate::render::mesh) fn prepare_ranges(
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    material_instances: Res<RenderMaterialInstances>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    bindings: Option<Res<MaterialBindGroupAllocators>>,
) {
    let StaticMeshInstanceBuffers {
        groups,
        pages,
        ranges,
        ..
    } = &mut *buffers;
    for (&entity, candidate) in ranges.iter_mut() {
        let Some(candidate) = candidate else { continue };
        candidate.ready = (|| {
            let group = groups.get(&candidate.owner)?;
            let bound = group.prepared.as_ref().ok()?;
            let geometry = ShadowDrawGeometry::get(candidate.source.mesh?, &meshes, &allocator)?;
            let mesh = geometry.mesh;
            let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
                return None;
            };
            let index = geometry.index?;
            if count == 0 || index.range.start.checked_add(count)? > index.range.end {
                return None;
            }
            let material = candidate.source.material?.untyped();
            let prepared = materials.get(material)?;
            if mesh.primitive_topology() != PrimitiveTopology::TriangleList
                || mesh.has_morph_targets()
                || mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
                || mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
                || material_instances.mesh_material(entity) != Some(material)
                || prepared.binding.slot != bound.key.rows.material_slot
                || prepared.properties.reads_view_transmission_texture
                || !matches!(
                    prepared.properties.alpha_mode,
                    AlphaMode::Opaque | AlphaMode::Mask(_)
                )
            {
                return None;
            }
            material_instances.bind_group(entity, &materials, bindings.as_deref()?)?;
            let rows = absolute_range(&group.range, &candidate.rows)?;
            let page = pages.get_mut(&group.page)?;
            let page_start = page.plan.as_ref().map_or(0, |plan| plan.start());
            if rows.start < page_start || rows.end > page_start + page.count || page.buffer.is_none() {
                return None;
            }
            page.used_by_ranges = true;
            Some(rows)
        })();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_exactly_cover_their_parent_including_empty_quadrants() {
        let storage = StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY; 12])).unwrap();
        let borrow = || {
            StaticMeshInstanceRange::new(
                Entity::PLACEHOLDER,
                Entity::PLACEHOLDER,
                &storage,
                AssetId::default(),
                AssetId::default(),
                4..11,
            )
            .unwrap()
        };
        assert!(borrow().with_children([0..2, 2..2, 2..5, 5..7]).is_some());
        assert!(borrow().with_children([0..2, 3..3, 3..5, 5..7]).is_none());
        assert!(borrow().with_children([0..2, 1..3, 3..5, 5..7]).is_none());
        assert!(borrow().with_children([0..2, 2..3, 3..5, 5..6]).is_none());
    }

    #[test]
    fn ranges_use_the_group_offset_and_never_enter_adjacent_groups() {
        assert_eq!(absolute_range(&(7..19), &(0..12)), Some(7..19));
        assert_eq!(absolute_range(&(7..19), &(4..8)), Some(11..15));
        assert!(absolute_range(&(7..19), &(8..8)).is_none());
        assert!(absolute_range(&(7..19), &(6..5)).is_none());
        assert!(absolute_range(&(7..19), &(8..13)).is_none());
        assert!(absolute_range(&(u32::MAX - 8..u32::MAX), &(4..10)).is_none());
    }

    #[test]
    fn reflected_range_borrows_one_physical_owner_and_upload_witness() {
        let mut world = World::new();
        let owner = world.spawn_empty().id();
        let main = world.spawn_empty().id();
        let mirror = world.spawn_empty().id();
        let storage = StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY; 8])).unwrap();
        let source = StaticMeshInstanceRange::new(
            owner, main, &storage, AssetId::default(), AssetId::default(), 0..8,
        )
        .and_then(|range| range.with_children([0..4, 4..4, 4..6, 6..8]))
        .unwrap();
        let reflected = source.for_eye(mirror);
        assert_eq!((source.eye, reflected.eye), (main, mirror));
        assert_eq!(source.owner, reflected.owner);
        assert_eq!(source.rows, reflected.rows);
        assert!(Weak::ptr_eq(&source.poses, &reflected.poses));
        assert!(Arc::ptr_eq(source.partition.as_ref().unwrap(), reflected.partition.as_ref().unwrap()));
    }
}
