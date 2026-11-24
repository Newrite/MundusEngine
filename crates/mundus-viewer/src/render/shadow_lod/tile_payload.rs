//! Rigid tile caster inputs derived from the validated packed placement source.

use super::{
    tile_coverage::{TileCoord, TileGrid, WorldBounds},
    tile_pages::{CatalogError, PageDescriptor, PageRequest, PageRevision, TilePages},
};
use mundus_vfs::{RangeRead, Vfs};
use mundus_world::{
    BaseAlpha, BaseGeometry, MeshGeometry, MipTail, Placement, PlacementPage, PlacementPageId,
    PlacementPages, Pose, WORLD_INDEX_KEY, WorldError, WorldIndex,
};
use std::{collections::BTreeMap, io, mem::size_of, ops::Range, sync::Arc};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum CasterGeometry {
    Mesh(usize),
    Primitive(usize),
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum CasterAlpha {
    Opaque,
    Mask { cutoff: u32, texture: Option<usize> },
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct CasterKey {
    pub geometry: CasterGeometry,
    pub alpha: CasterAlpha,
}

#[derive(Debug)]
pub struct CasterGroup {
    pub key: CasterKey,
    pub instances: Range<usize>,
}

#[derive(Debug)]
pub enum PayloadError {
    SourceNotPacked,
    World(WorldError),
    Read(io::Error),
    Catalog(CatalogError),
    InvalidDescriptor,
    ReadLimit,
    ResidentLimit,
    StalePage,
}

/// An ordered subset of one validated placement page. Keep authored ordinals separate
/// from raster instance offsets so excluded members cannot resolve through this packet.
pub(super) struct SelectedPage {
    pub id: PlacementPageId,
    pub mesh: usize,
    pub level: usize,
    pub index_count: u32,
    pub members: Box<[(usize, Pose)]>,
    pub bounds: WorldBounds,
}

impl SelectedPage {
    fn collect(
        &self,
        records: &[Placement],
        slots: &mut [u32],
        items: &mut Vec<(CasterKey, Pose, usize)>,
        caster_key: impl Fn(&str) -> Option<CasterKey>,
    ) -> Result<(), PayloadError> {
        let key = CasterKey {
            geometry: CasterGeometry::Mesh(self.mesh),
            alpha: CasterAlpha::Opaque,
        };
        for &(ordinal, pose) in &self.members {
            let record = records
                .get(ordinal)
                .ok_or(PayloadError::InvalidDescriptor)?;
            let slot = slots
                .get_mut(ordinal)
                .ok_or(PayloadError::InvalidDescriptor)?;
            if *slot != u32::MAX
                || record.marker.is_some()
                || record.pose != pose
                || caster_key(&record.base) != Some(key)
            {
                return Err(PayloadError::InvalidDescriptor);
            }
            // Reserve this ordinal. Packing assigns the actual raster slot in stock instance order.
            *slot = 0;
            items.push((key, pose, ordinal));
        }
        Ok(())
    }
}

/// Every selected writer uses the same physical mesh variant. Page rows share
/// the immutable member lists independently verified against the pack on I/O.
pub(super) struct SelectedPages {
    pub mesh: usize,
    pub level: usize,
    pub index_count: u32,
    pub bounds: WorldBounds,
    groups: BTreeMap<PlacementPageId, Vec<Arc<SelectedPage>>>,
}

impl SelectedPages {
    pub fn new(mut groups: impl Iterator<Item = Arc<SelectedPage>>) -> Option<Self> {
        let first = groups.next()?;
        let mut selected = Self {
            mesh: first.mesh,
            level: first.level,
            index_count: first.index_count,
            bounds: first.bounds,
            groups: BTreeMap::new(),
        };
        for group in std::iter::once(first).chain(groups) {
            if group.members.is_empty()
                || group.mesh != selected.mesh
                || group.level != selected.level
                || group.index_count != selected.index_count
            {
                return None;
            }
            selected.bounds = selected.bounds.union(group.bounds);
            selected.groups.entry(group.id).or_default().push(group);
        }
        Some(selected)
    }
}

#[derive(Clone)]
pub struct ShadowPageSource {
    selected: Option<Arc<SelectedPages>>,
    vfs: Vfs,
    world: Arc<WorldIndex>,
    pages: Arc<PlacementPages>,
    bases: Arc<BTreeMap<String, Option<CasterKey>>>,
    identity: Arc<()>,
    packed_digest: [u8; 32],
}

impl ShadowPageSource {
    pub fn open(vfs: Vfs, space: &str) -> Result<Self, PayloadError> {
        let world = Arc::new(
            WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).map_err(PayloadError::Read)?)
                .map_err(PayloadError::World)?,
        );
        let pages =
            Arc::new(PlacementPages::read(&vfs, world, space).map_err(PayloadError::World)?);
        Self::from_pages(pages)
    }

    pub fn from_pages(pages: Arc<PlacementPages>) -> Result<Self, PayloadError> {
        let (vfs, world) = pages.source();
        let packed_digest = vfs
            .packed_input_digest("placement-pages/")
            .ok_or(PayloadError::SourceNotPacked)?;
        let vfs = vfs.clone();
        let world = world.clone();
        let meshes: BTreeMap<_, _> = world
            .meshes
            .iter()
            .enumerate()
            .map(|(slot, mesh)| (mesh.id.as_str(), slot))
            .collect();
        let textures: BTreeMap<_, _> = world
            .textures
            .iter()
            .enumerate()
            .map(|(slot, texture)| (texture.id.as_str(), slot))
            .collect();
        let mut bases = BTreeMap::new();
        for (slot, base) in world.base_objects.iter().enumerate() {
            let geometry = match &base.geometry {
                BaseGeometry::Primitive { .. } => Some(CasterGeometry::Primitive(slot)),
                BaseGeometry::Mesh { mesh } => {
                    let slot = *meshes
                        .get(mesh.as_str())
                        .ok_or(PayloadError::InvalidDescriptor)?;
                    world.meshes[slot]
                        .skin
                        .is_none()
                        .then_some(CasterGeometry::Mesh(slot))
                }
            };
            let alpha = match base.alpha {
                BaseAlpha::Opaque {} => Some(CasterAlpha::Opaque),
                BaseAlpha::Mask { cutoff } => {
                    let texture = base
                        .base_color_texture
                        .as_deref()
                        .map(|id| {
                            textures
                                .get(id)
                                .copied()
                                .ok_or(PayloadError::InvalidDescriptor)
                        })
                        .transpose()?;
                    Some(CasterAlpha::Mask {
                        cutoff: cutoff.to_bits(),
                        texture,
                    })
                }
                BaseAlpha::Blend { .. } => None,
            };
            bases.insert(
                base.id.clone(),
                geometry
                    .zip(alpha)
                    .map(|(geometry, alpha)| CasterKey { geometry, alpha }),
            );
        }
        Ok(Self {
            selected: None,
            vfs,
            world,
            pages,
            bases: Arc::new(bases),
            identity: Arc::new(()),
            packed_digest,
        })
    }

    pub(super) fn select(&self, pages: Arc<SelectedPages>) -> Result<Self, PayloadError> {
        if self.selected.is_some()
            || pages
                .groups
                .keys()
                .any(|id| self.placement_count(*id).is_none())
        {
            return Err(PayloadError::InvalidDescriptor);
        }
        Ok(Self {
            selected: Some(pages),
            identity: Arc::new(()),
            ..self.clone()
        })
    }

    pub(super) fn selection(&self) -> Option<&Arc<SelectedPages>> {
        self.selected.as_ref()
    }

    pub(super) fn descriptors(&self) -> Box<dyn ExactSizeIterator<Item = &PlacementPage> + '_> {
        let pages = self.pages.pages();
        match &self.selected {
            None => Box::new(pages.iter()),
            Some(selected) => Box::new(selected.groups.keys().map(|id| {
                let index = pages
                    .binary_search_by_key(id, |page| page.id)
                    .expect("validated immutable page selection");
                &pages[index]
            })),
        }
    }

    pub fn world(&self) -> &WorldIndex {
        &self.world
    }

    pub fn packed_digest(&self) -> [u8; 32] {
        self.packed_digest
    }

    pub fn placement_count(&self, id: PlacementPageId) -> Option<usize> {
        let pages = self.pages.pages();
        let slot = pages.binary_search_by_key(&id, |page| page.id).ok()?;
        Some(pages[slot].placement_count)
    }

    pub fn caster_key(&self, base: &str) -> Option<CasterKey> {
        self.bases.get(base).copied().flatten()
    }

    pub fn placements(&self) -> &Arc<PlacementPages> {
        &self.pages
    }

    pub(super) fn identity(&self) -> &Arc<()> {
        &self.identity
    }

    pub(super) fn owns(&self, payloads: &ShadowPagePayloads) -> bool {
        Arc::ptr_eq(&self.identity, &payloads.identity)
    }

    pub fn catalog(
        &self,
        grid: Arc<TileGrid>,
        apron: u32,
        link_limit: u64,
        payload_limit: u64,
    ) -> Result<ShadowPagePayloads, PayloadError> {
        let mut coverage = TilePages::with_grid(self.descriptors().len(), link_limit, grid, apron);
        for page in self.descriptors() {
            if let Some(selected) = &self.selected {
                coverage
                    .set_bounded_page(
                        page.id,
                        selected.groups[&page.id]
                            .iter()
                            .map(|g| g.bounds)
                            .reduce(WorldBounds::union)
                            .ok_or(PayloadError::InvalidDescriptor)?,
                        false,
                    )
                    .map_err(PayloadError::Catalog)?;
                continue;
            }
            let bounds = WorldBounds::new(
                page.bounds.min.map(f64::from),
                page.bounds.max.map(f64::from),
            )
            .ok_or(PayloadError::InvalidDescriptor)?;
            let needs_alpha = page.bases.iter().any(|name| {
                matches!(
                    self.bases.get(name),
                    Some(Some(CasterKey {
                        alpha: CasterAlpha::Mask { .. },
                        ..
                    }))
                )
            });
            coverage
                .set_bounded_page(page.id, bounds, needs_alpha)
                .map_err(PayloadError::Catalog)?;
        }
        coverage.finish_catalog().map_err(PayloadError::Catalog)?;
        Ok(ShadowPagePayloads {
            identity: self.identity.clone(),
            coverage,
            resident: BTreeMap::new(),
            limit: payload_limit,
            bytes: 0,
        })
    }

    /// Prepare one demanded page on the I/O lane. The pack reader verifies
    /// the descriptor's digest, bounds and authored poses before we group.
    pub fn prepare(
        &self,
        request: PayloadRequest,
        read_limit: u64,
        packet_limit: u64,
    ) -> Result<PreparedShadowPage, PayloadError> {
        if !Arc::ptr_eq(&request.source, &self.identity) {
            return Err(PayloadError::StalePage);
        }
        let id = request.id;
        let pages = self.pages.pages();
        let descriptor = &pages[pages
            .binary_search_by_key(&id, |page| page.id)
            .map_err(|_| PayloadError::InvalidDescriptor)?];
        if Vfs::range_read_bound(0..descriptor.byte_len(), descriptor.byte_len())
            .is_none_or(|bytes| bytes > read_limit)
        {
            return Err(PayloadError::ReadLimit);
        }
        let capacity =
            u64::try_from(descriptor.placement_count).map_err(|_| PayloadError::ResidentLimit)?;
        let selection = self
            .selected
            .as_ref()
            .map(|s| s.groups.get(&id).ok_or(PayloadError::InvalidDescriptor))
            .transpose()?;
        let member_capacity = match selection {
            Some(groups) => groups
                .iter()
                .try_fold(0u64, |n, g| n.checked_add(g.members.len() as u64))
                .ok_or(PayloadError::ResidentLimit)?,
            None => capacity,
        };
        let upper = member_capacity
            .checked_mul(size_of::<Pose>() as u64 + size_of::<CasterGroup>() as u64)
            .and_then(|bytes| bytes.checked_add(capacity.checked_mul(4)?))
            .ok_or(PayloadError::ResidentLimit)?;
        if upper > packet_limit {
            return Err(PayloadError::ResidentLimit);
        }
        let records = self.pages.read_page(id).map_err(PayloadError::World)?;
        let mut items = Vec::with_capacity(member_capacity as usize);
        let mut slots = vec![u32::MAX; records.len()].into_boxed_slice();
        let mut unresolved = 0;
        if let Some(groups) = selection {
            for group in groups {
                group.collect(&records, &mut slots, &mut items, |base| {
                    self.caster_key(base)
                })?;
            }
        } else {
            for (ordinal, record) in records.into_iter().enumerate() {
                let key = self
                    .bases
                    .get(&record.base)
                    .ok_or(PayloadError::InvalidDescriptor)?;
                if let Some(key) = key.filter(|_| record.marker.is_none()) {
                    items.push((key, record.pose, ordinal));
                } else {
                    unresolved += 1;
                }
            }
            items.sort_by_key(|(key, _, _)| *key);
        }
        let groups: Vec<_> = items
            .chunk_by(|a, b| a.0 == b.0)
            .scan(0, |offset, chunk| {
                let first = *offset;
                *offset += chunk.len();
                Some(CasterGroup {
                    key: chunk[0].0,
                    instances: first..*offset,
                })
            })
            .collect();
        let mut poses = Vec::with_capacity(items.len());
        for (_, pose, ordinal) in items {
            slots[ordinal] = u32::try_from(poses.len()).map_err(|_| PayloadError::ResidentLimit)?;
            poses.push(pose);
        }
        let poses = poses.into_boxed_slice();
        let groups = groups.into_boxed_slice();
        let bytes = size_of_val(&*poses) as u64
            + size_of_val(&*groups) as u64
            + size_of_val(&*slots) as u64;
        Ok(PreparedShadowPage {
            request,
            digest: descriptor.payload_digest().into(),
            groups,
            poses,
            slots,
            unresolved,
            bytes,
        })
    }

    /// A producer can share one immutable texture across all pages using it.
    /// Keep the complete authored mip chain until coverage warrants a coarser tail.
    pub fn alpha_tail(&self, texture: usize) -> Option<MipTail> {
        let asset = self.world.textures.get(texture)?;
        if asset.format != mundus_world::TextureFormat::BaseColorSrgb {
            return None;
        }
        asset.layout()?.tail(0)
    }

    pub fn read_alpha(&self, texture: usize, read_limit: u64) -> Result<RangeRead, PayloadError> {
        let asset = self
            .world
            .textures
            .get(texture)
            .ok_or(PayloadError::InvalidDescriptor)?;
        let tail = self
            .alpha_tail(texture)
            .ok_or(PayloadError::InvalidDescriptor)?;
        let resource_len = tail.range.end;
        if Vfs::range_read_bound(tail.range.clone(), resource_len)
            .is_none_or(|bytes| bytes > read_limit)
        {
            return Err(PayloadError::ReadLimit);
        }
        self.vfs
            .read_range_exact_measured(&asset.key, tail.range, resource_len)
            .map_err(PayloadError::Read)
    }

    /// Load the full-detail rigid source with the same recipe for every tile.
    /// A replacement silhouette requires its own projected error and alpha proof.
    pub fn read_mesh(&self, mesh: usize, read_limit: u64) -> Result<MeshGeometry, PayloadError> {
        self.read_mesh_level(mesh, 0, read_limit)
    }

    pub fn read_mesh_level(
        &self,
        mesh: usize,
        level: usize,
        read_limit: u64,
    ) -> Result<MeshGeometry, PayloadError> {
        let asset = self
            .world
            .meshes
            .get(mesh)
            .filter(|mesh| mesh.skin.is_none())
            .ok_or(PayloadError::InvalidDescriptor)?;
        let range = asset.range(level).ok_or(PayloadError::InvalidDescriptor)?;
        let len = asset.byte_len().ok_or(PayloadError::InvalidDescriptor)?;
        if Vfs::range_read_bound(range.clone(), len).is_none_or(|bytes| bytes > read_limit) {
            return Err(PayloadError::ReadLimit);
        }
        let loaded = self
            .vfs
            .read_range_exact_measured(&asset.key, range, len)
            .map_err(PayloadError::Read)?;
        asset
            .decode_lod(level, &loaded.bytes)
            .map_err(PayloadError::World)
    }

    /// Authored displacement bounds permit opaque silhouette trials. A mask
    /// keeps the original mesh until a separate alpha-coverage proof exists.
    pub fn experimental_opaque_level(
        &self,
        key: CasterKey,
        texel_meters: f64,
        max_error_texels: f64,
    ) -> Option<usize> {
        let CasterGeometry::Mesh(mesh) = key.geometry else {
            return None;
        };
        let asset = self
            .world
            .meshes
            .get(mesh)
            .filter(|mesh| mesh.skin.is_none())?;
        let max_error = texel_meters * max_error_texels;
        if !max_error.is_finite() || max_error <= 0. || texel_meters <= 0. {
            return None;
        }
        if key.alpha != CasterAlpha::Opaque {
            return Some(0);
        }
        asset
            .lods
            .iter()
            .rposition(|lod| f64::from(lod.error) <= max_error)
    }
}

pub struct PayloadRequest {
    id: PlacementPageId,
    source: Arc<()>,
    page: PageDescriptor<PlacementPageId>,
}

pub struct PreparedShadowPage {
    request: PayloadRequest,
    pub digest: Box<str>,
    pub groups: Box<[CasterGroup]>,
    pub poses: Box<[Pose]>,
    slots: Box<[u32]>,
    /// These records still require the ordinary shadow owner to cover them.
    pub unresolved: usize,
    bytes: u64,
}

impl PreparedShadowPage {
    pub fn caster(&self, ordinal: usize) -> Option<(CasterKey, Pose)> {
        self.caster_slot(ordinal).map(|(_, key, pose)| (key, pose))
    }

    pub(super) fn caster_slot(&self, ordinal: usize) -> Option<(u32, CasterKey, Pose)> {
        let slot = *self.slots.get(ordinal)? as usize;
        let pose = *self.poses.get(slot)?;
        let group = self
            .groups
            .partition_point(|group| group.instances.end <= slot);
        Some((slot as u32, self.groups.get(group)?.key, pose))
    }
}

pub struct DrawRequest {
    id: PlacementPageId,
    request: PageRequest<PlacementPageId>,
}

pub struct ShadowPagePayloads {
    identity: Arc<()>,
    coverage: TilePages<PlacementPageId>,
    resident: BTreeMap<PlacementPageId, PreparedShadowPage>,
    limit: u64,
    bytes: u64,
}

impl ShadowPagePayloads {
    pub fn coverage(&self) -> &TilePages<PlacementPageId> {
        &self.coverage
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn request(&self, id: PlacementPageId) -> Option<PayloadRequest> {
        if self.current_payload(id).is_some() {
            return None;
        }
        Some(PayloadRequest {
            id,
            source: self.identity.clone(),
            page: self.coverage.request_descriptor(id)?,
        })
    }

    pub(super) fn current_payload(&self, id: PlacementPageId) -> Option<&PreparedShadowPage> {
        let packet = self.resident.get(&id)?;
        self.coverage
            .descriptor_current(&packet.request.page)
            .then_some(packet)
    }

    /// Only hand a complete rigid packet to the static upload owner. Columns
    /// with unresolved records retain the ordinary shadow path until it can
    /// prove coverage through an independent overlay.
    pub fn request_draws(&self, id: PlacementPageId) -> Option<(DrawRequest, &PreparedShadowPage)> {
        let packet = self.current_payload(id)?;
        if packet.unresolved != 0 || !self.coverage.page_needs_draws(id) {
            return None;
        }
        Some((
            DrawRequest {
                id,
                request: self.coverage.request_page(id)?,
            },
            packet,
        ))
    }

    /// The upload owner supplies the physically prepared draw and fixed
    /// alpha generations. Source and placement revisions may have advanced.
    pub fn confirm_draws(
        &mut self,
        request: DrawRequest,
        ready: PageRevision,
    ) -> Result<(), PayloadError> {
        let packet = self
            .current_payload(request.id)
            .ok_or(PayloadError::StalePage)?;
        if packet.unresolved != 0 {
            return Err(PayloadError::StalePage);
        }
        self.coverage
            .confirm_page(request.request, ready)
            .map_err(PayloadError::Catalog)
    }

    pub fn withdraw_draws(&mut self, id: PlacementPageId) -> Result<(), PayloadError> {
        self.coverage
            .withdraw_page(id)
            .map_err(PayloadError::Catalog)
    }

    /// Runtime placement or asset edits without a complete authored diff
    /// revoke this packed snapshot, including its previously empty columns.
    pub fn invalidate_source(&mut self) {
        self.coverage.invalidate_source();
        self.resident.clear();
        self.bytes = 0;
    }

    /// A CPU packet is reusable across the tiles that reference its page. It
    /// does not certify that GPU buffers, the alpha view or overlay are ready.
    pub fn publish(&mut self, packet: PreparedShadowPage) -> Result<(), PayloadError> {
        let id = packet.request.id;
        if !Arc::ptr_eq(&self.identity, &packet.request.source)
            || !self.coverage.descriptor_current(&packet.request.page)
        {
            return Err(PayloadError::StalePage);
        }
        let old = self.resident.get(&id).map_or(0, |page| page.bytes);
        let total = (self.bytes - old)
            .checked_add(packet.bytes)
            .filter(|bytes| *bytes <= self.limit)
            .ok_or(PayloadError::ResidentLimit)?;
        self.resident.insert(id, packet);
        self.bytes = total;
        Ok(())
    }

    pub fn column(
        &self,
        tile: TileCoord,
    ) -> Option<impl Iterator<Item = (PlacementPageId, &PreparedShadowPage)> + Clone> {
        for id in self.coverage.required_pages(tile).ok()? {
            self.current_payload(id)?;
        }
        Some(
            self.coverage
                .required_pages(tile)
                .ok()?
                .map(|id| (id, &self.resident[&id])),
        )
    }

    pub fn evict_cpu_payload(&mut self, id: PlacementPageId) {
        if let Some(old) = self.resident.remove(&id) {
            self.bytes -= old.bytes;
        }
    }
}

#[cfg(test)]
mod selected_tests {
    use super::*;

    #[test]
    fn cohort_requires_one_variant_and_disjoint_member_ordinals_per_page() {
        let make = |x, level, ordinal| {
            Arc::new(SelectedPage {
                id: PlacementPageId {
                    cell: [x, 0],
                    shard: 0,
                },
                mesh: 5,
                level,
                index_count: 12,
                members: vec![(ordinal, Pose::IDENTITY)].into_boxed_slice(),
                bounds: WorldBounds::new([x as f64; 3], [x as f64 + 1.; 3]).unwrap(),
            })
        };
        let first = make(0, 1, 0);
        assert!(SelectedPages::new([first.clone(), make(3, 2, 1)].into_iter()).is_none());
        let cohort =
            SelectedPages::new([first.clone(), make(0, 1, 1), make(3, 1, 0)].into_iter()).unwrap();
        assert_eq!(cohort.groups.len(), 2);
        let mut slots = [u32::MAX; 2];
        let rows = ["one", "two"].map(|id| Placement {
            id: id.into(),
            pose: Pose::IDENTITY,
            base: "oak".into(),
            marker: None,
            origin: None,
        });
        let key = |_: &str| {
            Some(CasterKey {
                geometry: CasterGeometry::Mesh(5),
                alpha: CasterAlpha::Opaque,
            })
        };
        let mut items = Vec::new();
        for group in &cohort.groups[&first.id] {
            group.collect(&rows, &mut slots, &mut items, key).unwrap();
        }
        assert_eq!(items.iter().map(|i| i.2).collect::<Vec<_>>(), [0, 1]);
        assert!(first.collect(&rows, &mut slots, &mut items, key).is_err());
        assert!(
            cohort.groups[&make(3, 1, 0).id][0]
                .collect(&rows, &mut [u32::MAX; 2], &mut Vec::new(), key)
                .is_ok()
        );
    }

    #[test]
    fn opaque_selection_preserves_instance_order_and_rejects_mismatched_members() {
        let rows = [1., 2., 3.].map(|x| Placement {
            id: x.to_string(),
            pose: Pose {
                translation: [x, 0., 0.],
                ..Pose::IDENTITY
            },
            base: String::from("oak"),
            marker: None,
            origin: None,
        });
        let selection = |members| SelectedPage {
            id: PlacementPageId {
                cell: [0, 0],
                shard: 0,
            },
            mesh: 5,
            level: 2,
            index_count: 12,
            members,
            bounds: WorldBounds::new([0.; 3], [4.; 3]).unwrap(),
        };
        let valid = [(2, rows[2].pose), (0, rows[0].pose)];
        let key = CasterKey {
            geometry: CasterGeometry::Mesh(5),
            alpha: CasterAlpha::Opaque,
        };
        let collect = |members: &[(usize, Pose)], key, rows: &[Placement]| {
            let mut slots = [u32::MAX; 3];
            let mut items = vec![];
            selection(members.into()).collect(rows, &mut slots, &mut items, |_| Some(key))?;
            Ok::<_, PayloadError>((items, slots))
        };
        let (items, slots) = collect(&valid, key, &rows).unwrap();
        assert_eq!(items.iter().map(|i| i.2).collect::<Vec<_>>(), [2, 0]);
        assert_eq!(slots[1], u32::MAX);
        assert!(collect(&[valid[0], valid[0]], key, &rows).is_err());
        assert!(collect(&[(1, rows[0].pose)], key, &rows).is_err());
        assert!(collect(&[(3, rows[0].pose)], key, &rows).is_err());
        assert!(
            collect(
                &valid,
                CasterKey {
                    geometry: CasterGeometry::Mesh(4),
                    ..key
                },
                &rows
            )
            .is_err()
        );
        assert!(
            collect(
                &valid,
                CasterKey {
                    alpha: CasterAlpha::Mask {
                        cutoff: 0,
                        texture: None
                    },
                    ..key
                },
                &rows
            )
            .is_err()
        );
        let mut marked = rows;
        marked[0].marker = Some(mundus_world::PlacementMarker::Inspectable);
        assert!(collect(&valid, key, &marked).is_err());
    }
}
