//! A region's immutable crown mesh and the exact stock rows it can replace.

use super::*;
use bevy_asset::{Handle, load_embedded_asset};
use bevy_math::{Mat4, Vec3};
use bevy_mesh::VertexBufferLayout;
use bevy_platform::time::Instant;
use bevy_render::{
    dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
    render_resource::{
        BufferInitDescriptor, BufferUsages, CachedPipelineState, CompareFunction, DepthBiasState,
        DepthStencilState, PrimitiveState, StencilState, VertexAttribute, VertexFormat, VertexState,
    },
    renderer::RenderQueue,
};
use bevy_shader::ShaderCacheError;
use std::{
    collections::BTreeMap,
    sync::{Mutex, atomic::AtomicBool},
    time::Duration,
};

/// The current stock binding for a cooked authored-alpha canopy cohort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForestCanopyMaskBinding {
    /// The authored mask has uniform alpha one and samples no texture.
    Solid,
    /// The texture streamer owns the resident authored mask.
    Authored {
        image: AssetId<Image>,
        texture: TextureId,
    },
    /// Extraction verified the stream's canonical white default image before
    /// the authored mask became resident. Queueing still verifies the live binding.
    WhitePlaceholder,
    /// Keep a cohort without a usable stock mask binding in the logical roster.
    Pending,
}

/// Raster inputs shared by a cohort of authenticated rigid forest sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForestCanopyAlpha {
    Opaque,
    Mask {
        cutoff_bits: u32,
        binding: ForestCanopyMaskBinding,
    },
}

/// A complete cohort sharing a material and raster policy.
pub struct ForestCanopySource {
    pub members: Box<[ForestShadowMember]>,
    pub alpha: ForestCanopyAlpha,
    pub layers: RenderLayers,
}

/// Immutable authored runs and the complete ordinary draw roster covering them.
pub struct ForestCanopyRoster(StaticMeshStockRoster);

impl ForestCanopyRoster {
    pub fn new(stock: StaticMeshStockRoster, logical: &[StaticMeshCanonicalRows]) -> Option<Self> {
        stock.matches_row_coverage(logical).then_some(Self(stock))
    }
}

struct CanopyGeometry {
    index_offset: u64,
    index_count: u32,
    min_texel: f64,
    light_elevation: [f64; 2],
}

impl CanopyGeometry {
    fn new(
        byte_len: usize,
        vertex_count: u32,
        index_count: u32,
        min_texel: f64,
        light_elevation: [f64; 2],
    ) -> Option<Self> {
        let index_offset = u64::from(vertex_count) * 12;
        let [min, max] = light_elevation;
        (vertex_count >= 3
            && index_count > 0
            && index_count.is_multiple_of(3)
            && index_offset + u64::from(index_count) * 4 == byte_len as u64
            && min_texel.is_finite()
            && min_texel > 0.
            && (0. ..=90.).contains(&min)
            && (min..=90.).contains(&max))
        .then_some(Self {
            index_offset,
            index_count,
            min_texel,
            light_elevation,
        })
    }

    fn eligible(&self, projection: CanopyProjection) -> bool {
        projection.texel >= self.min_texel
            && (self.light_elevation[0]..=self.light_elevation[1]).contains(&projection.elevation)
    }
}

/// Certified source coverage is independent of the proxy's single physical row.
pub struct ForestDirectionalCanopy {
    pub(super) sources: Box<[ForestCanopySource]>,
    pub(super) covered: CoveredShadowCasters,
    probes: Box<[(MainEntity, Entity)]>,
    fingerprint: [u8; 32],
    bytes: Arc<[u8]>,
    geometry: CanopyGeometry,
    pub receipt: Arc<ForestDirectionalReceipt>,
}

impl ForestDirectionalCanopy {
    /// The ordered logical runs come from the current cooked canopy product.
    /// The upload contains world-space float32x3 positions followed by u32 indices.
    #[expect(
        clippy::too_many_arguments,
        reason = "complete regional source and geometry certificate"
    )]
    pub fn new(
        sources: Box<[ForestCanopySource]>,
        roster: &ForestCanopyRoster,
        fingerprint: [u8; 32],
        bytes: Arc<[u8]>,
        vertex_count: u32,
        index_count: u32,
        min_texel: f64,
        light_elevation: [f64; 2],
        receipt: Arc<ForestDirectionalReceipt>,
    ) -> Option<Self> {
        let geometry = CanopyGeometry::new(
            bytes.len(),
            vertex_count,
            index_count,
            min_texel,
            light_elevation,
        )?;
        let mut ids = MainEntityHashSet::default();
        if sources.iter().any(|source| {
            let Some(first) = source.members.first() else {
                return true;
            };
            matches!(source.alpha, ForestCanopyAlpha::Mask { cutoff_bits, .. }
                    if !(0. ..=1.).contains(&f32::from_bits(cutoff_bits)))
                || source.members.iter().any(|member| {
                    !ids.insert(member.main)
                        || member.poses.is_none()
                        || member.source.material != first.source.material
                        || !roster.0.binding(
                            member.main,
                            member.source.material,
                            member.source.members,
                        )
                })
        }) || ids.is_empty()
            || !roster.0.permits(&ids)
        {
            return None;
        }
        let covered: CoveredShadowCasters = sources
            .iter()
            .flat_map(|source| &source.members)
            .map(|member| (member.main, member.render))
            .collect();
        let probes = covered
            .iter()
            .step_by(covered.len().div_ceil(16))
            .map(|(&main, &render)| (main, render))
            .collect();
        Some(Self {
            sources,
            covered,
            probes,
            fingerprint,
            bytes,
            geometry,
            receipt,
        })
    }

    /// Authenticated stock cohorts and their extracted bindings for this canopy.
    pub fn sources(&self) -> &[ForestCanopySource] {
        &self.sources
    }

    pub(super) fn eligible(&self, projection: CanopyProjection) -> bool {
        self.geometry.eligible(projection)
    }

    pub(super) fn visible_source_support(
        &self,
        mut visible: impl FnMut(Entity, MainEntity) -> bool,
    ) -> bool {
        // Only apply a full region when the stock visibility cut includes
        // some of its source groups. Edge regions can leave their children
        // eligible without testing the entire roster against the projection.
        let required = self.probes.len().div_ceil(4);
        self.probes
            .iter()
            .filter(|&&(main, render)| visible(render, main))
            .nth(required - 1)
            .is_some()
    }

    pub(super) fn materials_current(
        &self,
        layers: &RenderLayers,
        materials: &ErasedRenderAssets<PreparedMaterial>,
        images: &RenderAssets<GpuImage>,
        allocators: &MaterialBindGroupAllocators,
    ) -> Option<bool> {
        let mut uses_white_placeholder = false;
        for source in &self.sources {
            if !layers.intersects(&source.layers) {
                return None;
            }
            let material = materials.get(source.members[0].source.material.untyped())?;
            if !material.properties.shadows_enabled {
                return None;
            }
            match source.alpha {
                ForestCanopyAlpha::Opaque
                    if material.properties.alpha_mode == AlphaMode::Opaque => {}
                ForestCanopyAlpha::Mask {
                    cutoff_bits,
                    binding,
                } => {
                    let (image, texture) = match binding {
                        ForestCanopyMaskBinding::Solid
                            if material.properties.alpha_mode
                                == AlphaMode::Mask(f32::from_bits(cutoff_bits))
                                && material.standard_shadow_mask().is_none() =>
                        {
                            continue;
                        }
                        ForestCanopyMaskBinding::Solid => return None,
                        ForestCanopyMaskBinding::Authored { image, texture } => {
                            (image, Some(texture))
                        }
                        ForestCanopyMaskBinding::WhitePlaceholder => {
                            uses_white_placeholder = true;
                            (AssetId::default(), None)
                        }
                        ForestCanopyMaskBinding::Pending => return None,
                    };
                    let mask = material.standard_shadow_mask()?;
                    let gpu = images.get(image)?;
                    if mask.image != image
                        || mask.cutoff_bits != cutoff_bits
                        || texture.is_some_and(|texture| gpu.texture.id() != texture)
                        || material.standard_base_color_binding(allocators)?
                            != (gpu.texture_view.id(), gpu.sampler.id())
                    {
                        return None;
                    }
                }
                ForestCanopyAlpha::Opaque => return None,
            }
        }
        Some(uses_white_placeholder)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct CanopyProjection {
    texel: f64,
    elevation: f64,
}

impl CanopyProjection {
    pub(super) fn current(world: &World, stamp: &ShadowOverlayView) -> Option<Self> {
        let clip = Mat4::from_cols_array(&stamp.clip_from_world.map(f32::from_bits));
        let LightEntity::Directional { light_entity, .. } = world.get::<LightEntity>(stamp.view)?
        else {
            return None;
        };
        let light = world.get::<ExtractedDirectionalLight>(*light_entity)?;
        let up = light.transform.back().dot(Vec3::Y);
        Self::from_clip(clip, stamp.size, up)
    }

    pub(super) fn from_clip(clip: Mat4, [width, height]: [u32; 2], up: f32) -> Option<Self> {
        let projection = clip.transpose();
        let x = 2. / (projection.x_axis.truncate().length() * width as f32);
        let y = 2. / (projection.y_axis.truncate().length() * height as f32);
        let elevation = f64::from(up.clamp(-1., 1.)).asin().to_degrees();
        (x.is_finite() && y.is_finite() && elevation.is_finite()).then_some(Self {
            texel: f64::from(x.min(y)),
            elevation,
        })
    }
}

pub(super) type ForestCanopyBinding =
    Arc<dyn core::ops::Deref<Target = ForestDirectionalCanopy> + Send + Sync>;

/// Raster-ready regional geometry and the directional view that requested it.
pub struct ForestDirectionalCanopyOffer {
    pub eye: MainEntity,
    pub sun: MainEntity,
    pub clip_from_world: [u32; 16],
    /// Half-open XZ bounds of the owning hierarchy node in integer metres.
    pub cell: [[i128; 2]; 2],
    /// The producer owns the source roster and its reservations until the last offer drops.
    pub canopy: ForestCanopyBinding,
}

impl ForestDirectionalCanopyOffer {
    pub(super) fn overlaps(&self, other: &Self) -> bool {
        cells_overlap(&self.cell, &other.cell)
    }
}

/// Cooked world-space float32x3 positions followed by u32 indices. The
/// fingerprint identifies those immutable bytes and their raster quality.
pub struct RegionalCanopyMesh {
    pub(super) fingerprint: [u8; 32],
    upload: Mutex<Option<Arc<RegionalCanopyUpload>>>,
    geometry: CanopyGeometry,
}

struct RegionalCanopyUpload {
    bytes: Arc<[u8]>,
    _owner: Arc<dyn Send + Sync>,
}

impl RegionalCanopyMesh {
    pub fn new(
        fingerprint: [u8; 32],
        bytes: Arc<[u8]>,
        vertex_count: u32,
        index_count: u32,
        min_texel: f64,
        light_elevation: [f64; 2],
        owner: Arc<dyn Send + Sync>,
    ) -> Option<Self> {
        let upload = RegionalCanopyUpload {
            bytes,
            _owner: owner,
        };
        let geometry = CanopyGeometry::new(
            upload.bytes.len(),
            vertex_count,
            index_count,
            min_texel,
            light_elevation,
        )?;
        Some(Self {
            fingerprint,
            upload: Mutex::new(Some(Arc::new(upload))),
            geometry,
        })
    }

    /// Release the optional upload payload while preserving the mesh identity.
    /// A concurrent upload holds its own reference and keeps the host charge.
    pub fn reclaim_upload(&self) -> u64 {
        self.upload
            .lock()
            .unwrap()
            .take()
            .map_or(0, |upload| upload.bytes.len() as u64)
    }

    pub(super) fn eligible(&self, projection: CanopyProjection) -> bool {
        self.geometry.eligible(projection)
    }

    pub(super) fn fits_buffer(&self, limit: u64) -> bool {
        self.geometry.index_offset + u64::from(self.geometry.index_count) * 4 <= limit
    }
}

/// The actual C3 submission for one regional mesh allocation.
#[derive(Clone, Copy)]
pub(super) struct RegionalCanopySubmission {
    pub(super) view: RetainedViewEntity,
    pub(super) clip: [u32; 16],
    pub(super) frame: u32,
    pub(super) stock_independent: bool,
}

impl RegionalCanopySubmission {
    fn matches(self, eye: MainEntity, sun: MainEntity, clip: [u32; 16]) -> bool {
        self.stock_independent
            && self.view == RetainedViewEntity::new(sun, Some(eye), 3)
            && self.clip == clip
    }
}

#[derive(Default)]
struct RegionalCanopyBacking {
    resident: Weak<Resident>,
    submission: Option<RegionalCanopySubmission>,
    rejected: Option<RegionalCanopyRejection>,
    // Completion is asynchronous. The latest admission event outlives both
    // the current scoped denial and the physical proof it can revoke.
    latest: Option<RegionalCanopyEvent>,
}

#[derive(Clone, Copy)]
struct RegionalCanopyEvent {
    frame: u32,
    rejected: bool,
}

impl RegionalCanopyEvent {
    fn precedes(self, frame: u32) -> bool {
        (1..=i32::MAX as u32).contains(&frame.wrapping_sub(self.frame))
    }
}

struct RegionalCanopyRejection {
    view: RetainedViewEntity,
    clip: [u32; 16],
    frame: u32,
}

impl RegionalCanopyRejection {
    fn matches(&self, view: RetainedViewEntity, clip: [u32; 16]) -> bool {
        self.view == view && self.clip == clip
    }
}

/// A regional mesh's GPU readiness and most recent physical submission.
#[derive(Default)]
pub struct RegionalCanopyReceipt {
    backing: Mutex<RegionalCanopyBacking>,
    stock_depends_on_coverage: AtomicBool,
}

impl RegionalCanopyReceipt {
    /// The renderer has prepared a current GPU allocation.
    pub fn ready(&self) -> bool {
        self.backing.lock().unwrap().resident.strong_count() != 0
    }

    /// Most recent frame that physically drew the current allocation.
    pub fn frame(&self) -> Option<u32> {
        let backing = self.backing.lock().unwrap();
        if backing.resident.strong_count() == 0 {
            return None;
        }
        Some(backing.submission?.frame)
    }

    /// Most recent physical submission of the current allocation to this C3 projection.
    pub fn submitted_to(&self, eye: MainEntity, sun: MainEntity, clip: [u32; 16]) -> Option<u32> {
        let backing = self.backing.lock().unwrap();
        let submission = backing.submission?;
        (backing.resident.strong_count() != 0
            && submission.matches(eye, sun, clip))
        .then_some(submission.frame)
    }

    /// The renderer could not grant stock-independent coverage for this projection.
    pub fn rejected_for(&self, eye: MainEntity, sun: MainEntity, clip: [u32; 16]) -> bool {
        self.backing.lock().unwrap().rejected.as_ref().is_some_and(|rejection| {
            rejection.matches(RetainedViewEntity::new(sun, Some(eye), 3), clip)
        })
    }

    pub(super) fn reject(&self, eye: MainEntity, sun: MainEntity, clip: [u32; 16], frame: u32) {
        let mut backing = self.backing.lock().unwrap();
        let view = RetainedViewEntity::new(sun, Some(eye), 3);
        let event = RegionalCanopyEvent { frame, rejected: true };
        if let Some(submission) = &mut backing.submission
            && submission.view == view
            && submission.clip == clip
            && !event.precedes(submission.frame)
        {
            // Keep the physical draw proof needed to pin this allocation again.
            submission.stock_independent = false;
        }
        if backing.latest.is_none_or(|latest| latest.frame == frame || latest.precedes(frame)) {
            backing.latest = Some(event);
            backing.rejected = Some(RegionalCanopyRejection { view, clip, frame });
        }
    }

    /// Preserve this draw during pressure while the current offer still qualifies.
    pub fn retain_for_stock_coverage(&self) {
        self.stock_depends_on_coverage
            .store(true, Ordering::Release);
    }

    fn retains_stock_coverage(&self) -> bool {
        self.stock_depends_on_coverage.load(Ordering::Acquire)
    }

    pub(super) fn prepare(&self, resident: &Arc<Resident>, frame: u32) {
        let mut backing = self.backing.lock().unwrap();
        let prepared = Arc::downgrade(resident);
        if !Weak::ptr_eq(&backing.resident, &prepared) {
            backing.resident = prepared;
            backing.submission = None;
            if backing.latest.is_none_or(|latest| latest.precedes(frame)) {
                backing.latest = Some(RegionalCanopyEvent { frame, rejected: false });
            }
        }
    }

    pub(super) fn record(&self, mut submission: RegionalCanopySubmission, resident: Weak<Resident>) {
        let mut backing = self.backing.lock().unwrap();
        if resident.strong_count() == 0 || !Weak::ptr_eq(&backing.resident, &resident) {
            return;
        }
        let frame = submission.frame;
        if let Some(latest) = backing.latest
            && !latest.precedes(frame)
        {
            if latest.frame != frame {
                return;
            }
            submission.stock_independent &= !latest.rejected;
        } else {
            backing.latest = Some(RegionalCanopyEvent { frame, rejected: false });
        }
        backing.submission = Some(submission);
        if submission.stock_independent
            && backing.rejected.as_ref().is_some_and(|rejection| {
                rejection.matches(submission.view, submission.clip)
                    && (1..=i32::MAX as u32).contains(&frame.wrapping_sub(rejection.frame))
            })
        {
            backing.rejected = None;
        }
    }
}

/// A regional draw and optional transition-time set of stock groups that it
/// owns for this projection. The producer authenticates each excluded group
/// against the same source generation as the cooked mesh.
#[derive(Clone)]
pub struct RegionalCanopyOffer {
    pub eye: MainEntity,
    pub sun: MainEntity,
    pub clip_from_world: [u32; 16],
    pub cell: [[i128; 2]; 2],
    pub mesh: Arc<RegionalCanopyMesh>,
    pub excluded: Arc<[Entity]>,
    pub receipt: Arc<RegionalCanopyReceipt>,
    /// Return admission denials so the held startup eye can require ordinary coverage.
    pub startup: bool,
}

impl RegionalCanopyOffer {
    pub(super) fn retains_stock_coverage(&self) -> bool {
        self.receipt.retains_stock_coverage()
    }

    pub(super) fn overlaps(&self, other: &Self) -> bool {
        cells_overlap(&self.cell, &other.cell)
    }

    pub(super) fn reject(&self, frame: u32) {
        if self.startup {
            self.receipt.reject(self.eye, self.sun, self.clip_from_world, frame);
        }
    }
}

#[derive(Debug)]
pub(super) enum CanopyUploadError {
    HostBody,
    FrameUploadBudget,
    GpuPressure,
    BufferSize,
    GpuReservation,
}

impl CanopyUploadError {
    pub(super) fn needs_stock(&self) -> bool {
        matches!(self, Self::GpuPressure | Self::BufferSize | Self::GpuReservation)
    }
}

fn cells_overlap(a: &[[i128; 2]; 2], b: &[[i128; 2]; 2]) -> bool {
    (0..2).all(|axis| a[0][axis] < b[1][axis] && b[0][axis] < a[1][axis])
}

/// Resident opaque region meshes use the shared shadow memory account.
#[derive(Resource)]
pub struct ForestCanopyGeometry {
    budget: DedicatedGpuBudget,
    resident: BTreeMap<[u8; 32], Arc<Resident>>,
    pipeline: Option<CachedRenderPipelineId>,
    legacy_uploaded: bool,
    upload_elapsed: Duration,
}

pub(super) struct Resident {
    pub(super) buffer: Buffer,
    pub(super) index_offset: u64,
    pub(super) index_count: u32,
    _reservation: DedicatedGpuReservation,
}

pub(super) const C3_GATE_TRACE: &str =
    "bevy_pbr::render::shadow_tile_overlay::forest_directional::queue::c3_gate";

impl ForestCanopyGeometry {
    pub fn new(budget: DedicatedGpuBudget) -> Self {
        Self {
            budget,
            resident: BTreeMap::new(),
            pipeline: None,
            legacy_uploaded: false,
            upload_elapsed: Duration::ZERO,
        }
    }

    pub(super) fn reset_device(&mut self) {
        self.resident.clear();
        self.pipeline = None;
    }

    pub(super) fn begin(
        &mut self,
        world: &World,
        requested: impl Iterator<Item = [u8; 32]> + Clone,
        reclaim_cold: bool,
    ) {
        self.legacy_uploaded = false;
        self.upload_elapsed = Duration::ZERO;
        if reclaim_cold && self.budget.pressure() > 0 {
            self.resident
                .retain(|key, _| requested.clone().any(|request| &request == key));
        }
        if let Some(queue) = world.get_resource::<RenderQueue>() {
            self.budget.fence_retired(queue);
        }
    }

    /// Withdraw cold geometry first, then low-priority regional requests.
    /// The caller does this before pinning and restores stock for retired draws.
    pub(super) fn reclaim(
        &mut self,
        requested: impl DoubleEndedIterator<Item = [u8; 32]> + Clone,
        protected: impl Fn(&[u8; 32]) -> bool,
    ) {
        let mut shortage = self.budget.pressure();
        if shortage == 0 {
            return;
        }

        let mut reclaimed = 0;
        self.resident.retain(|key, resident| {
            if shortage == 0 || protected(key) || requested.clone().any(|request| &request == key) {
                return true;
            }
            let bytes = resident._reservation.bytes();
            reclaimed += bytes;
            shortage = shortage.saturating_sub(bytes);
            false
        });
        for key in requested.rev() {
            if shortage == 0 {
                break;
            }
            if !protected(&key)
                && let Some(resident) = self.resident.remove(&key)
            {
                let bytes = resident._reservation.bytes();
                reclaimed += bytes;
                shortage = shortage.saturating_sub(bytes);
            }
        }
        if reclaimed != 0 {
            tracing::debug!(
                bytes = reclaimed,
                remaining_shortage = shortage,
                "independent forest canopy GPU reclaimed"
            );
        }
    }

    pub(super) fn ready_regional(&self, offer: &RegionalCanopyOffer) -> Option<Arc<Resident>> {
        let resident = self.resident.get(&offer.mesh.fingerprint)?;
        let receipt = offer.receipt.backing.lock().unwrap();
        (receipt.submission.is_some() && Weak::ptr_eq(&Arc::downgrade(resident), &receipt.resident))
            .then(|| resident.clone())
    }

    pub(super) fn ready_pipeline(
        &self,
        world: &World,
    ) -> Option<(CachedRenderPipelineId, RenderPipeline)> {
        let id = self.pipeline?;
        let cache = world.get_resource::<PipelineCache>()?;
        Some((id, cache.get_render_pipeline(id)?.clone()))
    }

    pub(super) fn pipeline_failed(&self, world: &World) -> bool {
        self.pipeline.is_some_and(|id| {
            world.get_resource::<PipelineCache>().is_some_and(|cache| {
                matches!(
                    cache.get_render_pipeline_state(id),
                    CachedPipelineState::Err(
                        ShaderCacheError::ProcessShaderError(_) | ShaderCacheError::CreateShaderModule(_)
                    )
                )
            })
        })
    }

    pub(super) fn trace_regional_pipeline(&self, world: &World, frame: u32) {
        let pipeline_state = self.pipeline.and_then(|id| {
            let cache = world.get_resource::<PipelineCache>()?;
            Some(cache.get_render_pipeline_state(id))
        });
        tracing::trace!(target: C3_GATE_TRACE, frame, pipeline = ?self.pipeline,
            ?pipeline_state, "C3 canopy pipeline unavailable");
    }

    const FRAME_UPLOAD_TIME: Duration = Duration::from_micros(400);

    pub(super) fn pipeline(
        &mut self,
        world: &World,
    ) -> Option<(CachedRenderPipelineId, RenderPipeline)> {
        let cache = world.get_resource::<PipelineCache>()?;
        let prepass = world.get_resource::<PrepassPipeline>()?;
        if !prepass.depth_clip_control_supported {
            return None;
        }
        let id = match self.pipeline {
            Some(id) => id,
            None => {
                let shader: Handle<Shader> =
                    load_embedded_asset!(world, "forest_directional_canopy.wesl");
                let id = cache.queue_render_pipeline(RenderPipelineDescriptor {
                    label: Some("directional_canopy_depth".into()),
                    layout: vec![prepass.view_layout_no_motion_vectors.clone()],
                    vertex: VertexState {
                        shader,
                        buffers: vec![VertexBufferLayout {
                            array_stride: 12,
                            step_mode: VertexStepMode::Vertex,
                            attributes: vec![VertexAttribute {
                                format: VertexFormat::Float32x3,
                                offset: 0,
                                shader_location: 0,
                            }],
                        }],
                        ..Default::default()
                    },
                    primitive: PrimitiveState {
                        cull_mode: Some(Face::Back),
                        unclipped_depth: true,
                        ..Default::default()
                    },
                    depth_stencil: Some(DepthStencilState {
                        format: CORE_3D_SHADOW_MAP_FORMAT,
                        depth_write_enabled: Some(true),
                        depth_compare: Some(CompareFunction::GreaterEqual),
                        stencil: StencilState::default(),
                        bias: DepthBiasState::default(),
                    }),
                    ..Default::default()
                });
                cache.nominate_startup_render_pipeline(id);
                self.pipeline = Some(id);
                id
            }
        };
        Some((id, cache.get_render_pipeline(id)?.clone()))
    }

    pub(super) fn resident(
        &mut self,
        device: &RenderDevice,
        canopy: &ForestDirectionalCanopy,
    ) -> Option<Arc<Resident>> {
        self.upload(
            device,
            canopy.fingerprint,
            &canopy.bytes,
            &canopy.geometry,
            false,
        )
        .ok()
    }

    pub(super) fn regional(
        &mut self,
        device: &RenderDevice,
        mesh: &RegionalCanopyMesh,
    ) -> Result<Arc<Resident>, CanopyUploadError> {
        if let Some(resident) = self.resident.get(&mesh.fingerprint) {
            return Ok(resident.clone());
        }
        let upload = mesh.upload.lock().unwrap().clone()
            .ok_or(CanopyUploadError::HostBody)?;
        self.upload(
            device,
            mesh.fingerprint,
            &upload.bytes,
            &mesh.geometry,
            true,
        )
    }

    fn upload(
        &mut self,
        device: &RenderDevice,
        fingerprint: [u8; 32],
        bytes: &[u8],
        geometry: &CanopyGeometry,
        regional: bool,
    ) -> Result<Arc<Resident>, CanopyUploadError> {
        if let Some(resident) = self.resident.get(&fingerprint) {
            return Ok(resident.clone());
        }
        // Creation includes the mapped write. Cap repeated uploads by their
        // observed CPU time while guaranteeing progress for one large mesh.
        if self.upload_elapsed >= Self::FRAME_UPLOAD_TIME || (!regional && self.legacy_uploaded) {
            return Err(CanopyUploadError::FrameUploadBudget);
        }
        if self.budget.pressure() > 0 {
            return Err(CanopyUploadError::GpuPressure);
        }
        if bytes.len() as u64 > device.limits().max_buffer_size {
            return Err(CanopyUploadError::BufferSize);
        }
        let mut reservation = self.budget.reserve(bytes.len() as u64)
            .ok_or(CanopyUploadError::GpuReservation)?;
        reservation.begin_allocation();
        let start = Instant::now();
        let buffer = device.create_buffer_with_data(&BufferInitDescriptor {
            label: Some("regional canopy shadow geometry"),
            contents: bytes,
            usage: BufferUsages::VERTEX | BufferUsages::INDEX,
        });
        self.upload_elapsed += start.elapsed();
        let retired = buffer.clone();
        reservation.destroy_after_use(move || retired.destroy());
        reservation.confirm();
        let resident = Arc::new(Resident {
            buffer,
            index_offset: geometry.index_offset,
            index_count: geometry.index_count,
            _reservation: reservation,
        });
        self.resident.insert(fingerprint, resident.clone());
        self.legacy_uploaded |= !regional;
        Ok(resident)
    }
}

impl ForestDirectionalCanopyOffer {
    pub(super) fn fingerprint(&self) -> [u8; 32] {
        self.canopy.fingerprint
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn canopy_cells_overlap_only_with_shared_area() {
        let cell = [[-256, -256], [0, 0]];
        assert!(cells_overlap(&cell, &[[-128, -128], [128, 128]]));
        assert!(!cells_overlap(&cell, &[[0, -256], [256, 0]]));
        assert!(!cells_overlap(&cell, &[[-256, 0], [0, 256]]));
    }

    #[test]
    fn regional_submission_is_specific_to_the_eye_light_and_projection() {
        let mut world = World::new();
        let eye: MainEntity = world.spawn_empty().id().into();
        let sun: MainEntity = world.spawn_empty().id().into();
        let other: MainEntity = world.spawn_empty().id().into();
        let clip = [1; 16];
        let stamp = RegionalCanopySubmission {
            view: RetainedViewEntity::new(sun, Some(eye), 3),
            clip,
            frame: 17,
            stock_independent: true,
        };
        assert!(stamp.matches(eye, sun, clip));
        assert!(!stamp.matches(other, sun, clip));
        assert!(!stamp.matches(eye, other, clip));
        assert!(!stamp.matches(eye, sun, [0; 16]));
        assert!(
            !RegionalCanopySubmission {
                stock_independent: false,
                ..stamp
            }
            .matches(eye, sun, clip)
        );
        assert!(
            !RegionalCanopySubmission {
                view: RetainedViewEntity::new(sun, Some(eye), 2),
                ..stamp
            }
            .matches(eye, sun, clip)
        );
    }

    #[test]
    fn regional_rejection_is_specific_to_the_eye_light_and_projection() {
        let mut world = World::new();
        let eye = world.spawn_empty().id().into();
        let sun = world.spawn_empty().id().into();
        let other = world.spawn_empty().id().into();
        let clip = [1; 16];
        let receipt = RegionalCanopyReceipt::default();
        receipt.reject(eye, sun, clip, 17);
        assert!(receipt.rejected_for(eye, sun, clip));
        assert!(!receipt.rejected_for(other, sun, clip));
        assert!(!receipt.rejected_for(eye, other, clip));
        assert!(!receipt.rejected_for(eye, sun, [0; 16]));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore = "requires a native wgpu adapter"]
    fn a_new_projection_rejection_cannot_restore_older_live_coverage() {
        use bevy_app::App;
        use bevy_render::{RenderPlugin, dedicated_memory::DedicatedGpuLease};
        use bevy_tasks::{AsyncComputeTaskPool, IoTaskPool, TaskPoolBuilder};

        struct Lease;
        impl DedicatedGpuLease for Lease {
            fn confirm(&mut self) {}
            fn retire(&mut self) {}
        }

        let pool = || TaskPoolBuilder::new().num_threads(1).build();
        IoTaskPool::get_or_init(pool);
        AsyncComputeTaskPool::get_or_init(pool);
        let mut app = App::new();
        app.add_plugins((
            bevy_asset::AssetPlugin::default(),
            bevy_image::ImagePlugin::default(),
            bevy_mesh::MeshPlugin,
            RenderPlugin::default(),
        ));
        app.finish();
        let device = app.world().resource::<RenderDevice>();
        let mut geometry = ForestCanopyGeometry::new(DedicatedGpuBudget::new(
            |_| Some(Box::new(Lease)),
            || 0,
        ));
        let mesh = RegionalCanopyMesh::new([7; 32], Arc::new([0; 48]), 3, 3, 1., [0., 90.], Arc::new(()))
            .unwrap();
        let resident = geometry.regional(device, &mesh).unwrap();

        let mut world = World::new();
        let eye = world.spawn_empty().id().into();
        let sun = world.spawn_empty().id().into();
        let a = [1; 16];
        let b = [2; 16];
        let submission = RegionalCanopySubmission {
            view: RetainedViewEntity::new(sun, Some(eye), 3),
            clip: a,
            frame: 10,
            stock_independent: true,
        };
        let submit = |receipt: &RegionalCanopyReceipt, resident: &Arc<Resident>, clip, frame| {
            receipt.record(RegionalCanopySubmission { clip, frame, ..submission }, Arc::downgrade(resident));
        };
        let receipt = RegionalCanopyReceipt::default();
        receipt.prepare(&resident, 10);
        submit(&receipt, &resident, a, 10);
        assert_eq!(receipt.submitted_to(eye, sun, a), Some(10));
        receipt.reject(eye, sun, a, 11);
        assert_eq!(receipt.submitted_to(eye, sun, a), None);
        receipt.reject(eye, sun, b, 12);
        assert_eq!(receipt.frame(), Some(10), "the allocation still has drawn");
        assert_eq!(receipt.submitted_to(eye, sun, a), None);
        submit(&receipt, &resident, a, 10);
        submit(&receipt, &resident, b, 12);
        assert_eq!(receipt.submitted_to(eye, sun, a), None);
        assert_eq!(receipt.submitted_to(eye, sun, b), None);
        assert!(receipt.rejected_for(eye, sun, b));
        submit(&receipt, &resident, b, 13);
        assert_eq!(receipt.submitted_to(eye, sun, b), Some(13));
        assert!(!receipt.rejected_for(eye, sun, b));
        receipt.reject(eye, sun, b, 12);
        assert_eq!(receipt.submitted_to(eye, sun, b), Some(13));

        geometry.begin(&world, std::iter::empty(), false);
        let replacement = RegionalCanopyMesh::new([8; 32], Arc::new([0; 48]), 3, 3, 1., [0., 90.], Arc::new(()))
            .unwrap();
        let replacement = geometry.regional(device, &replacement).unwrap();
        receipt.prepare(&replacement, 14);
        submit(&receipt, &resident, b, 14);
        submit(&receipt, &replacement, b, 13);
        assert_eq!(receipt.frame(), None);
        submit(&receipt, &replacement, b, 14);
        assert_eq!(receipt.submitted_to(eye, sun, b), Some(14));
        receipt.prepare(&resident, 15);
        submit(&receipt, &resident, a, 10);
        assert_eq!(receipt.frame(), None);

        let wrapped = RegionalCanopyReceipt::default();
        wrapped.prepare(&resident, u32::MAX - 2);
        submit(&wrapped, &resident, a, u32::MAX - 2);
        wrapped.reject(eye, sun, a, u32::MAX - 1);
        wrapped.reject(eye, sun, b, u32::MAX);
        submit(&wrapped, &resident, a, u32::MAX - 2);
        assert_eq!(wrapped.submitted_to(eye, sun, a), None);
        submit(&wrapped, &resident, b, 0);
        assert_eq!(wrapped.submitted_to(eye, sun, b), Some(0));
        wrapped.prepare(&replacement, 1);
        submit(&wrapped, &resident, b, 1);
        assert_eq!(wrapped.frame(), None);
        submit(&wrapped, &replacement, b, 1);
        assert_eq!(wrapped.submitted_to(eye, sun, b), Some(1));
    }

    #[test]
    fn regional_admission_distinguishes_backing_denial_from_upload_wait() {
        assert!(CanopyUploadError::GpuReservation.needs_stock());
        assert!(CanopyUploadError::GpuPressure.needs_stock());
        assert!(CanopyUploadError::BufferSize.needs_stock());
        assert!(!CanopyUploadError::HostBody.needs_stock());
        assert!(!CanopyUploadError::FrameUploadBudget.needs_stock());
    }

    use super::*;
    use crate::{
        StaticMeshCanonicalRun, StaticMeshCoverageBasis, StaticMeshCoverageSlab,
        StaticMeshStockCoverage,
    };

    #[test]
    fn regional_canopy_rejects_invalid_layout_and_projection_limits() {
        for (byte_len, vertices, indices, texel, elevation) in [
            (36, 2, 3, 1., [0., 90.]),
            (36, 3, 0, 1., [0., 90.]),
            (52, 3, 4, 1., [0., 90.]),
            (47, 3, 3, 1., [0., 90.]),
            (49, 3, 3, 1., [0., 90.]),
            (48, 3, 3, 0., [0., 90.]),
            (48, 3, 3, f64::INFINITY, [0., 90.]),
            (48, 3, 3, 1., [-1., 90.]),
            (48, 3, 3, 1., [30., 20.]),
            (48, 3, 3, 1., [0., 91.]),
            (48, 3, 3, 1., [0., f64::NAN]),
        ] {
            assert!(
                RegionalCanopyMesh::new(
                    [1; 32],
                    vec![0; byte_len].into(),
                    vertices,
                    indices,
                    texel,
                    elevation,
                    Arc::new(()),
                )
                .is_none()
            );
        }
    }

    #[test]
    fn reclaiming_a_regional_upload_keeps_an_active_reader_charged() {
        let owner = Arc::new(());
        let charge = Arc::downgrade(&owner);
        let mesh = RegionalCanopyMesh::new([1; 32], Arc::new([0; 48]), 3, 3, 1., [0., 90.], owner)
            .unwrap();
        let reader = mesh.upload.lock().unwrap().clone().unwrap();

        assert_eq!(mesh.reclaim_upload(), 48);
        assert_eq!(mesh.reclaim_upload(), 0);
        assert!(charge.upgrade().is_some());
        assert_eq!(mesh.geometry.index_count, 3);
        assert_eq!(mesh.geometry.index_offset, 36);
        assert!(mesh.eligible(CanopyProjection {
            texel: 1.,
            elevation: 90.,
        }));

        drop(reader);
        assert!(charge.upgrade().is_none());
    }

    #[test]
    fn canopy_requires_complete_masked_stock_rows_and_a_separate_physical_mesh() {
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [7; 32],
            rows: 8.try_into().unwrap(),
        }]))
        .unwrap();
        let rows = |end| {
            StaticMeshCanonicalRows::new(
                &basis,
                Box::new([StaticMeshCanonicalRun {
                    slab: 0,
                    rows: 0..end,
                }]),
            )
            .unwrap()
        };
        let mut world = World::new();
        let draw = world.spawn_empty().id();
        let material = AssetId::default();
        let stock = StaticMeshStockRoster::new(Box::new([StaticMeshStockCoverage {
            draw: draw.into(),
            material,
            rows: rows(8),
        }]))
        .unwrap();
        let poses: Arc<[Affine3A]> = Arc::from([Affine3A::IDENTITY; 8]);
        let offer = |cutoff: f32, selected_rows, count| {
            let roster = ForestCanopyRoster::new(stock.clone(), &[rows(selected_rows)])?;
            ForestDirectionalCanopy::new(
                Box::new([ForestCanopySource {
                    members: Box::new([ForestShadowMember {
                        main: draw.into(),
                        render: draw,
                        source: OpaqueShadowSource {
                            mesh: AssetId::default(),
                            material,
                            members: 8,
                        },
                        poses: Some(Arc::downgrade(&poses)),
                    }]),
                    alpha: ForestCanopyAlpha::Mask {
                        cutoff_bits: cutoff.to_bits(),
                        binding: ForestCanopyMaskBinding::Pending,
                    },
                    layers: RenderLayers::default(),
                }]),
                &roster,
                [1; 32],
                Arc::from([0; 48]),
                3,
                count,
                6.,
                [5., 60.],
                Arc::default(),
            )
        };
        let canopy = offer(0.5, 8, 3).unwrap();
        for (texel, elevation, expected) in [
            (6., 5., true),
            (6., 60., true),
            (5.99, 30., false),
            (6., 4.99, false),
            (6., 60.01, false),
        ] {
            assert_eq!(
                canopy.eligible(CanopyProjection { texel, elevation }),
                expected
            );
        }
        assert!(offer(0.5, 7, 3).is_none());
        assert!(offer(0.5, 8, 4).is_none());
        assert!(offer(f32::NAN, 8, 3).is_none());
    }
}
