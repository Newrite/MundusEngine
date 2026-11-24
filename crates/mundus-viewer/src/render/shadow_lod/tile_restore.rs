//! Restore an authenticated physical atlas and lend its fenced receiver binding.
use super::{
    Surface,
    tile_atlas::{AtlasLayout, LightDepthRange, StageUnavailable, TileAtlas},
    tile_atlas_gpu::{EncodedTile, StaticTileAtlas},
    tile_coverage::{ReceiverFootprint, TileCoord, TileGrid, WorldBounds},
    tile_export::{Outcome, Readback, raster_policy},
    tile_pages::TilePages,
    tile_payload::{CasterAlpha, CasterGeometry, ShadowPageSource},
    tile_receiver::ReceiverTable,
};
use crate::{
    Pilot,
    config::{
        CookedShadowC2Restore, CookedShadowRestore, CookedShadowRestoreMode, CookedShadowUpload,
    },
    memory::{Account, BackingKind, Consumer, Lease, Memory},
    stream::Stream,
};
use bevy::{
    core_pipeline::{Core3d, Core3dSystems},
    diagnostic::FrameCount,
    pbr::ExtractedDirectionalLight,
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderStartup, RenderSystems,
        diagnostic::RawGpuPassSpans,
        render_resource::{Texture, TextureId, TextureView},
        renderer::{RenderContext, RenderGraph, RenderGraphSystems, RenderQueue, ViewQuery},
        sync_world::MainEntity,
        view::ExtractedView,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    PlacementPageId, PlacementPages, WorldIndex, WorldRepresentation,
    shadow_atlas::{
        AtlasIdentity, CatalogGrant, DepthConvention, DepthFormat, PREFIX, PRODUCER_VERSION,
        ShadowAtlas, TileCoord as PackedCoord, packed_input_stamp,
    },
};
use std::{
    collections::BTreeSet,
    error::Error,
    num::{NonZeroU32, NonZeroU64},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use wgpu::util::DeviceExt;

#[path = "tile_restore_c2.rs"]
mod c2;
#[allow(unused_imports, reason = "early C2 consumer integrates separately")]
pub(super) use c2::{C2AtlasDemand, C2Eye, View as C2View};

type Status<T> = Result<T, Box<dyn Error>>;
type IoResult<T> = Result<T, String>;
type ReadLayer = Task<IoResult<(Vec<u8>, u64)>>;

/// Two prepared C3 views, with one bounded table and resolve parameters each.
pub(super) fn early_receiver_buffer_bytes(table_bytes: u32) -> u64 {
    2 * (u64::from(table_bytes) + 80)
}

#[cfg(test)]
#[test]
fn restored_receiver_requires_fenced_exact_coverage() {
    use super::tile_atlas::{ReceiverTile, TileAtlas};

    let grid = Arc::new(TileGrid::new([0., 0., -1.], 1., 16, 64).unwrap());
    let mut coverage = TilePages::for_packed_depth(1, 64, grid.clone(), 3, 512);
    coverage
        .set_bounded_page(
            1_u32,
            WorldBounds::new([8., 8., -1.], [9., 9., 1.]).unwrap(),
            true,
        )
        .unwrap();
    coverage.finish_catalog().unwrap();

    let layout = AtlasLayout::new(16, 3, 1, 4000).unwrap();
    let mut atlas = TileAtlas::new(grid.clone(), layout, 512).unwrap();
    let tile = TileCoord { x: 0, y: 0 };
    let mut remaining = Duration::ZERO;
    let stage = atlas
        .reserve(
            tile,
            LightDepthRange::new(-10., 10.).unwrap(),
            &coverage,
            None,
            &mut remaining,
        )
        .unwrap();
    let corners = [[8., 8., 0.], [24., 8., 0.]];
    let footprint = grid.receiver_footprint(&corners, 1.).unwrap();
    assert!(atlas.receiver_table(&footprint, 3, &coverage, 1).is_none());
    assert!(atlas.acknowledge(stage, &coverage, true));

    let table = atlas.receiver_table(&footprint, 3, &coverage, 1).unwrap();
    let empty = TileCoord { x: 1, y: 0 };
    assert!(
        matches!(&table[..], [ReceiverTile::Resident(row), ReceiverTile::Empty(pos)]
        if row.tile == tile && *pos == empty)
    );
    let bytes = ReceiverTable::byte_len(&footprint).unwrap();
    assert!(ReceiverTable::encode(&footprint, &table, bytes).is_some());
    assert!(ReceiverTable::encode(&footprint, &table, bytes - 1).is_none());

    let other = TileGrid::new([0., 0., -1.], 1., 16, 64).unwrap();
    let foreign = other.receiver_footprint(&corners, 1.).unwrap();
    assert!(atlas.receiver_table(&foreign, 3, &coverage, 2).is_none());
    coverage.invalidate_source();
    assert!(atlas.receiver_table(&footprint, 3, &coverage, 2).is_none());
}

pub(crate) fn install(
    app: &mut App,
    config: CookedShadowRestore,
    upload: CookedShadowUpload,
    c2: Option<CookedShadowC2Restore>,
    original: &Vfs,
    index: &WorldIndex,
    resume_on_return: bool,
) -> Status<(Outcome, Option<Outcome>)> {
    if index.representation != WorldRepresentation::Cooked {
        return Err("shadow atlas restore requires a cooked immutable world".into());
    }
    let input = packed_input_stamp(original)?;
    let mode = config.mode;
    let (primary_upload, c2_restore) = if let Some(c2) = c2 {
        let (c3_upload, c2_upload) = c2
            .partition(&config, upload)
            .ok_or("invalid budget partition for simultaneous C2 and C3 restores")?;
        let mut restore = Restore::new(c2.source, c2_upload, input, index, resume_on_return)?;
        if c2.linked_mirror {
            let receiver = upload
                .raster
                .and_then(|raster| raster.receiver)
                .ok_or("linked mirror C2 requires the composed receiver")?;
            restore.c2_mirror_table_bytes = Some(receiver.table_bytes.get() as usize);
        }
        (c3_upload, Some(restore))
    } else {
        (upload, None)
    };
    let working_set = config.c2_resident_layers.is_some() || c2_restore.is_some();
    let primary = Restore::new(config, primary_upload, input, index, resume_on_return)?;
    let primary_outcome = primary.outcome.clone();
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Shadow, BackingKind::Dedicated);
    let render = app.sub_app_mut(RenderApp);
    if primary.shadow_tail_retention_bytes().is_some() {
        super::tile_runtime::install_shadow_tail_requests(render);
    }
    render
        .insert_resource(ShadowMemory(account))
        .insert_resource(primary)
        .add_systems(RenderStartup, reset_device)
        .add_systems(
            Render,
            retire_arrays
                .after(RenderSystems::Render)
                .before(RenderSystems::Cleanup),
        )
        .add_systems(ExtractSchedule, extract_owner.in_set(RestoreOwnerExtract))
        .add_systems(Core3d, restore.before(Core3dSystems::MainPass));
    let c2_outcome = c2_restore.map(|restore| {
        let outcome = restore.outcome.clone();
        render.insert_resource(C2Restore(restore));
        outcome
    });
    if mode == CookedShadowRestoreMode::Fenced {
        render.add_systems(
            RenderGraph,
            acknowledge_restore
                .after(RenderGraphSystems::Submit)
                .before(RenderGraphSystems::Finish),
        );
    }
    if working_set {
        render.add_systems(
            Render,
            c2::collect_views
                .in_set(RenderSystems::PrepareViews)
                .in_set(C2AtlasDemand),
        );
    }
    Ok((primary_outcome, c2_outcome))
}

#[derive(Clone)]
struct Owner {
    eye: Entity,
    root: Entity,
    sun: Entity,
    placements: Arc<PlacementPages>,
}

#[derive(SystemSet, Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct RestoreOwnerExtract;

impl PartialEq for Owner {
    fn eq(&self, other: &Self) -> bool {
        self.eye == other.eye
            && self.root == other.root
            && self.sun == other.sun
            && Arc::ptr_eq(&self.placements, &other.placements)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct SunPin {
    rays: [u32; 3],
    depth_bias: u32,
    normal_bias: u32,
}

impl SunPin {
    fn current(light: &ExtractedDirectionalLight) -> Self {
        Self {
            rays: (light.transform.rotation() * Vec3::NEG_Z)
                .to_array()
                .map(f32::to_bits),
            depth_bias: light.shadow_depth_bias.to_bits(),
            normal_bias: light.shadow_normal_bias.to_bits(),
        }
    }
}

/// A normal game keeps one fixed-sun atlas and its existing grants across temporary room loss.
#[derive(Default)]
struct SessionRoom {
    origin: Option<Arc<PlacementPages>>,
    observed: Option<Owner>,
}

impl SessionRoom {
    fn admits(&self, pages: &Arc<PlacementPages>) -> bool {
        self.origin
            .as_ref()
            .is_none_or(|origin| Arc::ptr_eq(origin, pages) || origin.shares_packed_source(pages))
    }
}

#[derive(Resource)]
struct ShadowMemory(Account);

impl ShadowMemory {
    fn reserve(&self, layout: AtlasLayout) -> Option<Lease> {
        if self.0.allows_growth() {
            self.0.reserve(layout.bytes())
        } else {
            None
        }
    }
}

/// A resolve bind group can outlive the atlas it sampled. Destroy the texture
/// explicitly when commands submitted on its creating queue have completed.
struct DepthArray {
    lane: &'static str,
    bytes: u64,
    texture: Texture,
    lease: Lease,
    queue: RenderQueue,
}

impl DepthArray {
    fn retire(mut self, frame: Option<u32>, reason: &'static str, projected_debt: u64) {
        let texture = self.texture.id();
        let lane = self.lane;
        let bytes = self.bytes;
        self.lease.retire();
        info!(target: "mundus_shadow_residency", event = "retire", lane, ?texture, bytes,
            retiring_after_frame = ?frame, reason, projected_debt, "restored shadow array");
        self.queue.on_submitted_work_done(move || {
            self.texture.destroy();
            drop(self.lease);
            info!(target: "mundus_shadow_residency", event = "release", lane, ?texture, bytes,
                retiring_after_frame = ?frame, "restored shadow array");
        });
    }
}

#[derive(Resource)]
pub(super) struct Restore {
    storage: Option<DepthArray>,
    config: CookedShadowRestore,
    upload: CookedShadowUpload,
    derived: Vfs,
    input: [u8; 32],
    world: String,
    space: String,
    owner: Option<Owner>,
    session: Option<SessionRoom>,
    c2_views: [Option<C2View>; 2],
    c2_mirror_table_bytes: Option<usize>,
    pin: Option<SunPin>,
    phase: Phase,
    outcome: Outcome,
}

#[derive(Resource)]
pub(super) struct C2Restore(pub(super) Restore);

enum Phase {
    Waiting,
    Planning(Task<IoResult<Plan>>),
    Admitting(Plan),
    Filling(Fill),
    C2(c2::WorkingSet),
    Ready {
        atlas: StaticTileAtlas,
        coverage: TilePages<PlacementPageId>,
        caster: RestoredCasterSource,
        identity: AtlasIdentity,
        atlas_bytes: u64,
    },
    Failed,
}

/// The physical texture identifies the one successful restore generation.
#[allow(dead_code, reason = "the early consumer integrates separately")]
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct RestoredAtlasKey {
    eye: Entity,
    sun: Entity,
    pub(super) texture: TextureId,
    // Whole-atlas C3 uses the sole texture generation. C2 can reuse its slots.
    pub(super) revision: Option<NonZeroU64>,
}

#[allow(dead_code, reason = "the early consumer integrates separately")]
pub(super) struct RestoredAtlas<'a> {
    pub(super) key: RestoredAtlasKey,
    pub(super) source: &'a ShadowPageSource,
    pub(super) identity: &'a AtlasIdentity,
    pub(super) grid: &'a Arc<TileGrid>,
    pub(super) layers: usize,
    pub(super) atlas_bytes: u64,
}

#[allow(dead_code, reason = "the early consumer integrates separately")]
pub(super) struct RestoredCasterSource {
    pub(super) source: ShadowPageSource,
    pub(super) mesh_slots: BTreeSet<usize>,
    pub(super) alpha_slots: Arc<BTreeSet<usize>>,
}

#[allow(dead_code, reason = "the early consumer integrates separately")]
pub(super) struct RestoredProof<'a> {
    pub(super) eye: Entity,
    pub(super) room: Entity,
    pub(super) sun: Entity,
    pub(super) texture: TextureId,
    pub(super) caster: &'a RestoredCasterSource,
    pub(super) placements: &'a Arc<PlacementPages>,
}

#[allow(dead_code, reason = "the early consumer integrates separately")]
impl Restore {
    pub(super) fn shadow_tail_retention_bytes(&self) -> Option<NonZeroU64> {
        self.config.shadow_tail_retention_bytes
    }

    /// Main-world extraction can use the authenticated source to collect
    /// candidate writer receipts before deferred render lights are applied.
    pub(super) fn proof_source(&self) -> Option<RestoredProof<'_>> {
        let Phase::Ready { atlas, caster, .. } = &self.phase else {
            return None;
        };
        self.proof(caster, atlas.texture_id())
    }

    #[allow(dead_code, reason = "early C2 consumer integrates separately")]
    pub(super) fn c2_proof_source(&self) -> Option<RestoredProof<'_>> {
        let Phase::C2(working) = &self.phase else {
            return None;
        };
        self.proof(&working.plan.caster, working.atlas.texture_id())
    }

    fn proof<'a>(
        &'a self,
        caster: &'a RestoredCasterSource,
        texture: TextureId,
    ) -> Option<RestoredProof<'a>> {
        let owner = self.owner.as_ref()?;
        // Owner admission already authenticated a reopened reader against this exact origin.
        let origin = self
            .session
            .as_ref()
            .and_then(|room| room.origin.as_ref())
            .unwrap_or(&owner.placements);
        Arc::ptr_eq(caster.source.placements(), origin).then_some(RestoredProof {
            eye: owner.eye,
            room: owner.root,
            sun: owner.sun,
            texture,
            caster,
            placements: &owner.placements,
        })
    }

    /// This is packed-source and physical coverage authority. A consumer
    /// independently owns the current stock phase and dynamic-writer proof.
    pub(super) fn ready(
        &self,
        eye: Entity,
        sun: Entity,
        light: &ExtractedDirectionalLight,
    ) -> Option<RestoredAtlas<'_>> {
        if !self.matches_current_sun(eye, sun, light) {
            return None;
        }
        let Phase::Ready {
            atlas,
            coverage,
            identity,
            atlas_bytes,
            ..
        } = &self.phase
        else {
            return None;
        };
        let proof = self.proof_source()?;
        Some(RestoredAtlas {
            key: RestoredAtlasKey {
                eye,
                sun,
                texture: proof.texture,
                revision: None,
            },
            source: &proof.caster.source,
            identity,
            grid: coverage.grid()?,
            layers: atlas.settled_resident_count()?,
            atlas_bytes: *atlas_bytes,
        })
    }

    #[allow(dead_code, reason = "early C2 consumer integrates separately")]
    pub(super) fn ready_c2(
        &self,
        recipient: (C2Eye, &C2View),
        light: &ExtractedDirectionalLight,
    ) -> Option<RestoredAtlas<'_>> {
        let (role, current) = recipient;
        let eye = self.owner.as_ref()?.eye;
        let sun = current.shadow.retained.main_entity.id();
        if !self.matches_current_sun(eye, sun, light) {
            return None;
        }
        let view = self.c2_views[role.index()]
            .as_ref()
            .filter(|view| *view == current)?;
        let Phase::C2(working) = &self.phase else {
            return None;
        };
        let proof = self.c2_proof_source()?;
        Some(RestoredAtlas {
            key: RestoredAtlasKey {
                eye,
                sun,
                texture: proof.texture,
                revision: Some(working.current_revision(role, view)?),
            },
            source: &proof.caster.source,
            identity: &working.plan.identity,
            grid: &working.plan.grid,
            layers: working.required_layers(),
            atlas_bytes: working.plan.layout.bytes(),
        })
    }

    fn matches_current_sun(
        &self,
        eye: Entity,
        sun: Entity,
        light: &ExtractedDirectionalLight,
    ) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|owner| owner.eye == eye && owner.sun == sun)
            && light.shadow_maps_enabled
            && self.pin == Some(SunPin::current(light))
    }

    pub(super) fn receiver(
        &mut self,
        key: RestoredAtlasKey,
        light: &ExtractedDirectionalLight,
        footprint: &ReceiverFootprint<'_>,
        submission: u64,
        table_byte_limit: usize,
    ) -> Option<(TextureView, ReceiverTable)> {
        let current = self.ready(key.eye, key.sun, light)?;
        if current.key != key {
            return None;
        }
        let apron = current.identity.grid.apron_texels;
        let Phase::Ready {
            atlas, coverage, ..
        } = &mut self.phase
        else {
            return None;
        };
        let (depth, table) =
            atlas.receiver(footprint, apron, coverage, submission, table_byte_limit)?;
        Some((depth.clone(), table))
    }

    #[allow(dead_code, reason = "early C2 consumer integrates separately")]
    pub(super) fn receiver_c2(
        &mut self,
        key: RestoredAtlasKey,
        light: &ExtractedDirectionalLight,
        footprint: &ReceiverFootprint<'_>,
        recipient: (C2Eye, &C2View),
        submission: u64,
        table_byte_limit: usize,
    ) -> Option<(TextureView, ReceiverTable)> {
        let current = self.ready_c2(recipient, light)?;
        if current.key != key {
            return None;
        }
        let apron = current.identity.grid.apron_texels;
        let Phase::C2(working) = &mut self.phase else {
            return None;
        };
        let (depth, table) = working.atlas.receiver(
            footprint,
            apron,
            &working.plan.coverage,
            submission,
            table_byte_limit,
        )?;
        Some((depth.clone(), table))
    }

    pub(super) fn c2_mirror_enabled(&self) -> bool {
        self.c2_mirror_table_bytes.is_some()
    }

    /// Acknowledge only after the matching queue submission has occurred.
    pub(super) fn acknowledge_reader(&mut self, key: RestoredAtlasKey, submission: u64) {
        let atlas = match &mut self.phase {
            Phase::Ready { atlas, .. } => atlas,
            Phase::C2(working) => &mut working.atlas,
            _ => return,
        };
        if atlas.texture_id() == key.texture {
            atlas.acknowledge_readers_after_submit(submission);
        }
    }
}

fn extract_owner(
    surface: Extract<Option<Res<Surface>>>,
    pilot: Extract<Res<Pilot>>,
    stream: Extract<Res<Stream>>,
    transforms: Extract<Query<&GlobalTransform>>,
    mut state: ResMut<Restore>,
    mut c2: Option<ResMut<C2Restore>>,
) {
    let owner = (|| {
        if pilot.space != state.space {
            return None;
        }
        let (root, placements) = stream.placement_page_source(&pilot.space)?;
        if transforms.get(root).ok()?.to_matrix() != Mat4::IDENTITY {
            return None;
        }
        Some(Owner {
            eye: surface.as_ref()?.main_camera,
            root,
            sun: stream.exterior_sun(&pilot.space)?,
            placements: Arc::clone(placements),
        })
    })();
    if let Some(c2) = c2.as_mut() {
        c2.0.set_owner(owner.clone());
    }
    state.set_owner(owner);
}

fn restore(
    view: ViewQuery<&ExtractedView>,
    lights: Query<(&MainEntity, &ExtractedDirectionalLight)>,
    queue: Res<RenderQueue>,
    frame: Res<FrameCount>,
    diagnostics: Option<Res<RawGpuPassSpans>>,
    mut state: ResMut<Restore>,
    mut c2: Option<ResMut<C2Restore>>,
    memory: Res<ShadowMemory>,
    mut ctx: RenderContext,
) {
    let view = view.into_inner().retained_view_entity;
    let Some(owner) = state.owner.clone() else {
        return;
    };
    if view.main_entity.id() != owner.eye
        || view.auxiliary_entity.is_some()
        || matches!(state.phase, Phase::Failed)
    {
        return;
    }
    let light = lights.iter().find_map(|(entity, light)| {
        (entity.id() == owner.sun && light.shadow_maps_enabled).then_some(light)
    });
    let Some(light) = light else {
        if state.session.is_some() {
            return;
        }
        if state.pin.is_some() {
            state.fail("restore no longer has a current extracted sun".to_owned());
        }
        if let Some(c2) = c2.as_mut()
            && c2.0.pin.is_some()
            && !matches!(c2.0.phase, Phase::Failed)
        {
            c2.0.fail("C2 restore no longer has a current extracted sun".to_owned());
        }
        return;
    };
    // A parked generation can serve the unchanged pin again. Queue admission
    // independently checks the exact current rays and both biases every frame.
    if state.session.is_some() && state.pin.is_some_and(|pin| pin != SunPin::current(light)) {
        return;
    }
    let capture = diagnostics.is_some();
    if let Err(error) = state.step(
        &mut ctx,
        &queue,
        &memory,
        owner.clone(),
        light,
        frame.0,
        capture,
    ) {
        state.fail(error.to_string());
    }
    // Start C2 after the C3 staging and body read have settled. The lanes
    // share one in-flight body while retaining independent atlas textures.
    if let Some(c2) = c2.as_mut() {
        let c2 = &mut c2.0;
        if c2.owner.as_ref() != Some(&owner) {
            return;
        }
        if let Phase::Ready { atlas_bytes, .. } = &state.phase
            && !matches!(c2.phase, Phase::Failed)
        {
            let allocating = matches!(c2.phase, Phase::Planning(_) | Phase::Admitting(_));
            if let Err(error) = c2.step(&mut ctx, &queue, &memory, owner, light, frame.0, capture) {
                c2.fail(error.to_string());
            } else if allocating && let Phase::C2(working) = &c2.phase {
                let c2_atlas_bytes = working.plan.layout.bytes();
                info!(
                    frame = frame.0,
                    c3_atlas_bytes = *atlas_bytes,
                    c2_atlas_bytes,
                    total_atlas_bytes = *atlas_bytes + c2_atlas_bytes,
                    gpu_staging_bound = working.plan.staging_bytes,
                    host_body_bound = working.plan.layer_bytes,
                    "composed packed shadow physical ownership"
                );
            }
        } else if matches!(state.phase, Phase::Failed)
            && c2.pin.is_some()
            && !matches!(c2.phase, Phase::Failed)
        {
            c2.fail("the shared authored shadow source was withdrawn".to_owned());
        }
    }
}

// This system also runs when the owning eye has left. By this point every
// producer and receiver in this frame has submitted its command buffer.
fn retire_arrays(
    frame: Res<FrameCount>,
    memory: Res<ShadowMemory>,
    mut c3: ResMut<Restore>,
    mut c2: Option<ResMut<C2Restore>>,
) {
    // The finer companion depends on C3. Retiring its backing may satisfy the
    // entire deficit, in which case all receivers keep the shared C3 source.
    if let Some(c2) = c2.as_mut() {
        c2.0.retire_under_pressure(&memory.0, frame.0);
    }
    c3.retire_under_pressure(&memory.0, frame.0);
}

fn reset_device(mut c3: ResMut<Restore>, mut c2: Option<ResMut<C2Restore>>) {
    c3.reset_device();
    if let Some(c2) = c2.as_mut() {
        c2.0.reset_device();
    }
}

fn acknowledge_restore(mut state: ResMut<Restore>, mut c2: Option<ResMut<C2Restore>>) {
    state.acknowledge_atlas_writes();
    if let Some(c2) = c2.as_mut() {
        c2.0.acknowledge_atlas_writes();
    }
}

impl Restore {
    fn new(
        config: CookedShadowRestore,
        upload: CookedShadowUpload,
        input: [u8; 32],
        index: &WorldIndex,
        resume_on_return: bool,
    ) -> Status<Self> {
        let derived = Vfs::new(vec![Mount::packed(&config.pack)?]);
        if derived.packed_input_digest(PREFIX) != Vfs::new(Vec::new()).packed_input_digest(PREFIX) {
            return Err("shadow atlas restore pack mixes authored and derived keys".into());
        }
        Ok(Self {
            storage: None,
            config,
            upload,
            derived,
            input,
            world: index.id.clone(),
            space: index.spawn.space.clone(),
            owner: None,
            session: resume_on_return.then(SessionRoom::default),
            c2_views: [None, None],
            c2_mirror_table_bytes: None,
            pin: None,
            phase: Phase::Waiting,
            outcome: Outcome::default(),
        })
    }

    fn retire_storage(&mut self, frame: Option<u32>, reason: &'static str, projected_debt: u64) {
        if let Some(storage) = self.storage.take() {
            storage.retire(frame, reason, projected_debt);
        }
    }

    fn reset_device(&mut self) {
        if !matches!(self.phase, Phase::Failed) {
            self.phase = Phase::Waiting;
        }
        self.retire_storage(None, "device_reset", 0);
        self.c2_views = [None, None];
    }

    fn retire_under_pressure(&mut self, account: &Account, frame: u32) {
        if self.storage.is_none() {
            return;
        }
        if matches!(self.phase, Phase::Failed) {
            self.retire_storage(Some(frame), "failed", 0);
        } else {
            let debt = account.pressure();
            if debt != 0 {
                self.phase = Phase::Waiting;
                self.retire_storage(Some(frame), "pressure", debt);
            }
        }
    }

    fn set_owner(&mut self, owner: Option<Owner>) {
        if let Some(session) = &mut self.session {
            if session.observed == owner {
                return;
            }
            session.observed = owner.clone();
            self.c2_views = [None, None];
            let active = self.owner.is_some();
            self.owner = owner.filter(|candidate| {
                !matches!(self.phase, Phase::Failed) && session.admits(&candidate.placements)
            });
            if !matches!(self.phase, Phase::Failed)
                && session.origin.is_some()
                && active != self.owner.is_some()
            {
                info!(c2 = self.config.c2_resident_layers.is_some(), room = ?self.owner.as_ref().map(|owner| owner.root),
                    "packed shadow restore room admission changed");
            }
            return;
        }
        if self.owner != owner && !matches!(self.phase, Phase::Waiting | Phase::Failed) {
            self.fail("restore source ownership changed".to_owned());
        }
        self.owner = owner;
    }

    fn acknowledge_atlas_writes(&mut self) {
        match &mut self.phase {
            Phase::Filling(fill) => fill.acknowledge_after_submit(),
            Phase::C2(working) => working.acknowledge_after_submit(),
            _ => {}
        }
    }

    fn fail(&mut self, error: String) {
        warn!(%error, "offline shadow atlas restore failed");
        self.phase = Phase::Failed;
        self.outcome.complete(Err(error));
    }

    fn step(
        &mut self,
        ctx: &mut RenderContext,
        queue: &RenderQueue,
        memory: &ShadowMemory,
        owner: Owner,
        light: &ExtractedDirectionalLight,
        app_frame: u32,
        capture: bool,
    ) -> Status<()> {
        let current = SunPin::current(light);
        if self.pin.is_some_and(|pin| pin != current) {
            return Err("restore effective sun changed".into());
        }
        let phase = std::mem::replace(&mut self.phase, Phase::Failed);
        self.phase = match phase {
            Phase::Waiting if !memory.0.allows_growth() => Phase::Waiting,
            Phase::Waiting => {
                let grid = Arc::new(TileGrid::new(
                    current.rays.map(|bits| f64::from(f32::from_bits(bits))),
                    self.upload.texel_meters,
                    128,
                    u64::from(self.upload.tile_links.get()),
                )?);
                let identity = AtlasIdentity {
                    packed_input: self.input,
                    world: self.world.clone(),
                    space: self.space.clone(),
                    raster_sun_bits: current.rays,
                    policy: raster_policy(light),
                    grid: grid.export_grid(3).ok_or("unsupported restore grid")?,
                    depth_format: DepthFormat::D32FloatLe,
                    depth_convention: DepthConvention::ReverseZ,
                    producer_version: PRODUCER_VERSION,
                };
                let config = self.config.clone();
                let upload = self.upload;
                let derived = self.derived.clone();
                let layer_limit = ctx.render_device().limits().max_texture_array_layers;
                if let Some(session) = &mut self.session {
                    session.origin = Some(owner.placements.clone());
                }
                self.pin = Some(current);
                Phase::Planning(IoTaskPool::get().spawn(async move {
                    Plan::read(
                        identity,
                        grid,
                        &derived,
                        &config,
                        upload,
                        owner.placements,
                        layer_limit,
                    )
                    .map_err(|error| error.to_string())
                }))
            }
            Phase::Planning(mut task) => {
                if let Some(plan) = block_on(poll_once(&mut task)) {
                    self.admit(ctx, queue, memory, plan?, app_frame)?
                } else {
                    Phase::Planning(task)
                }
            }
            Phase::Admitting(plan) => self.admit(ctx, queue, memory, plan, app_frame)?,
            Phase::C2(mut working) => {
                if working.step(
                    ctx,
                    &self.derived,
                    &self.c2_views,
                    self.c2_mirror_table_bytes,
                    app_frame,
                    capture,
                )? {
                    self.outcome.complete(Ok(()));
                }
                Phase::C2(working)
            }
            Phase::Filling(mut fill) => {
                if fill.step(ctx, &self.derived, app_frame, capture)? {
                    let id = fill.atlas.texture_id();
                    let body_bytes = fill.next as u64 * fill.plan.layer_bytes;
                    match fill.plan.mode {
                        CookedShadowRestoreMode::VerifyBitwise => {
                            info!(texture = ?id, tiles = fill.next, layer_bytes = fill.plan.layer_bytes,
                                body_bytes, gpu_staging_bytes = fill.plan.staging_bytes,
                                caster_raster_jobs = 0, "offline shadow atlas restored bitwise");
                        }
                        CookedShadowRestoreMode::Fenced => {
                            info!(texture = ?id, tiles = fill.next, app_frame, body_bytes,
                                atlas_bytes = fill.plan.layout.bytes(),
                                gpu_staging_bytes = fill.plan.staging_bytes,
                                depth_passes = fill.next, depth_pixels = body_bytes / 4,
                                bitwise_readbacks = 0, caster_raster_jobs = 0,
                                "fenced shadow atlas published");
                        }
                    }
                    self.outcome.complete(Ok(()));
                    Phase::Ready {
                        atlas: fill.atlas,
                        coverage: fill.plan.coverage,
                        caster: fill.plan.caster,
                        identity: fill.plan.identity,
                        atlas_bytes: fill.plan.layout.bytes(),
                    }
                } else {
                    Phase::Filling(fill)
                }
            }
            ready => ready,
        };
        Ok(())
    }

    fn admit(
        &mut self,
        ctx: &RenderContext,
        queue: &RenderQueue,
        memory: &ShadowMemory,
        plan: Plan,
        app_frame: u32,
    ) -> Status<Phase> {
        let Some(mut lease) = memory.reserve(plan.layout) else {
            return Ok(Phase::Admitting(plan));
        };
        let atlas = plan.allocate(ctx, queue)?;
        lease.confirm_upload(0, 0);
        let lane = if self.config.c2_resident_layers.is_some() {
            "c2"
        } else {
            "c3"
        };
        let bytes = plan.layout.bytes();
        info!(target: "mundus_shadow_residency", event = "confirm", lane,
            texture = ?atlas.texture_id(), bytes, app_frame, "restored shadow array");
        self.storage = Some(DepthArray {
            lane,
            bytes,
            texture: atlas.texture().clone(),
            lease,
            queue: queue.clone(),
        });
        if self.config.c2_resident_layers.is_some() {
            Ok(Phase::C2(c2::WorkingSet::new(ctx, plan, atlas)?))
        } else {
            Ok(Phase::Filling(Fill::new(ctx, plan, atlas)?))
        }
    }
}

struct Plan {
    atlas_record: Arc<ShadowAtlas>,
    identity: AtlasIdentity,
    layout: AtlasLayout,
    grid: Arc<TileGrid>,
    coverage: TilePages<PlacementPageId>,
    caster: RestoredCasterSource,
    receiver_depth: LightDepthRange,
    bounds: WorldBounds,
    tiles: Vec<TileCoord>,
    layer_bytes: u64,
    staging_bytes: u64,
    remaining_read: u64,
    c2_in_flight: usize,
    c2_read_window: Option<c2::ReadWindow>,
    mode: CookedShadowRestoreMode,
}

impl Plan {
    fn read(
        identity: AtlasIdentity,
        grid: Arc<TileGrid>,
        derived: &Vfs,
        config: &CookedShadowRestore,
        upload: CookedShadowUpload,
        placements: Arc<PlacementPages>,
        device_layers: u32,
    ) -> Status<Self> {
        let (source_vfs, source_world) = placements.source();
        if source_world.id != identity.world
            || packed_input_stamp(source_vfs)? != identity.packed_input
        {
            return Err(
                "restore placement catalog does not belong to the pinned world inputs".into(),
            );
        }
        let raster = upload
            .raster
            .ok_or("restore needs the cooked raster layout")?;
        let layer_bytes = identity.grid.body_bytes()?;
        let per_lease = staging_bytes(config.mode, layer_bytes)
            .filter(|bytes| *bytes <= config.staging_bytes.get())
            .ok_or("restore staging grant must hold the layer buffers and tile dimensions")?;
        let gpu_bytes = u64::from(upload.gpu_bytes.get())
            .checked_sub(raster.receiver.map_or(0, |receiver| {
                early_receiver_buffer_bytes(receiver.table_bytes.get())
            }))
            .ok_or("resolve buffers exceed the cooked GPU byte grant")?;
        let max_atlas = gpu_bytes
            .checked_sub(per_lease)
            .ok_or("restore staging and receiver buffers exceed the cooked GPU byte grant")?
            .min(u64::from(raster.atlas_bytes.get()));
        let manifest_bytes = derived.resource_len(&identity.catalog_key()?)?;
        let remaining_read = config
            .read_bytes
            .get()
            .checked_sub(manifest_bytes)
            .ok_or("restore catalog exceeds the total read grant")?;
        let bounds = world_bounds(placements.space().bounds)?;
        let [low, high] = grid.projected_depth(bounds)?;
        let receiver_depth = LightDepthRange::new(low - 1., high + 1.)
            .ok_or("restore has an invalid receiver range")?;
        let source = ShadowPageSource::from_pages(placements)
            .map_err(|error| format!("restore caster source: {error:?}"))?;
        let placements = source.placements();
        let mut mesh_slots = BTreeSet::new();
        let mut alpha_slots = BTreeSet::new();
        let mut coverage = TilePages::for_packed_depth(
            placements.pages().len(),
            u64::from(upload.tile_links.get()),
            grid.clone(),
            3,
            per_lease,
        );
        for page in placements.pages() {
            let mut needs_alpha = false;
            for base in &page.bases {
                let group = source
                    .caster_key(base)
                    .ok_or("restore found an unsupported caster base")?;
                let CasterGeometry::Mesh(slot) = group.geometry else {
                    return Err(
                        "restore found a non-mesh caster in the current packet catalog".into(),
                    );
                };
                mesh_slots.insert(slot);
                if let CasterAlpha::Mask { texture, .. } = group.alpha {
                    needs_alpha = true;
                    alpha_slots.extend(texture);
                }
            }
            coverage
                .set_bounded_page(page.id, world_bounds(page.bounds)?, needs_alpha)
                .map_err(|error| format!("restore caster coverage: {error:?}"))?;
        }
        coverage
            .finish_catalog()
            .map_err(|error| format!("restore caster coverage: {error:?}"))?;
        let columns = coverage
            .nonempty_columns()
            .ok_or("restore needs a closed caster catalog")?;
        let occupied = columns.len();
        let physical_limit = (max_atlas / layer_bytes).min(u64::from(device_layers));
        let working_limit = config.c2_resident_layers.map(|limit| limit.get());
        let resident_layers = resident_capacity(occupied, physical_limit, working_limit)
            .ok_or("restore layers exceed the atlas byte or device layer grant")?;
        let atlas_record = Arc::new(ShadowAtlas::read(
            derived,
            &identity,
            CatalogGrant {
                bytes: config.catalog_bytes.get(),
                tiles: occupied,
            },
        )?);
        if atlas_record.tile_count() != occupied {
            return Err(
                "restore occupied tile set differs from the current packed placement descriptors"
                    .into(),
            );
        }
        if working_limit.is_none() && u64::from(resident_layers) * layer_bytes > remaining_read {
            return Err("restore layers exceed the remaining read grant".into());
        }
        let layout = AtlasLayout::new(128, 3, resident_layers, max_atlas)
            .ok_or("restore layers exceed the atlas byte grant")?;
        // Keep the previously admitted layer count. Extra C2 writes share
        // only the staging allowance left after the atlas and resolves.
        let c2_in_flight = if working_limit.is_some() {
            c2_write_capacity(
                config.c2_in_flight_layers.map_or(1, NonZeroU32::get),
                layout.layers(),
                config.staging_bytes.get().min(gpu_bytes - layout.bytes()),
                per_lease,
            )
            .ok_or("the C2 atlas cannot reserve one upload lease")?
        } else {
            1
        };
        let c2_read_window = config.c2_read_window_ms.map(|period| c2::ReadWindow {
            burst_bytes: config.read_bytes.get(),
            duration: Duration::from_millis(u64::from(period.get())),
        });
        if c2_read_window.is_some_and(|window| window.burst_bytes < layer_bytes) {
            return Err("the C2 I/O burst must be large enough for one packed layer".into());
        }
        let staging_bytes = per_lease * c2_in_flight as u64;
        let tiles = columns.collect::<Vec<_>>();
        if tiles
            .iter()
            .any(|tile| atlas_record.tile(packed(*tile)).is_none())
        {
            return Err(
                "restore occupied tile set differs from the current packed placement descriptors"
                    .into(),
            );
        }
        let mut result = Self {
            atlas_record,
            identity,
            layout,
            grid,
            coverage,
            caster: RestoredCasterSource {
                source,
                mesh_slots,
                alpha_slots: Arc::new(alpha_slots),
            },
            receiver_depth,
            bounds,
            tiles,
            layer_bytes,
            staging_bytes,
            remaining_read,
            c2_in_flight,
            c2_read_window,
            mode: config.mode,
        };
        if working_limit.is_some() {
            result.validate_projections()?;
            result.tiles = Vec::new();
        }
        Ok(result)
    }

    fn validate_projections(&self) -> Status<()> {
        // The CPU slot recomputes the native reservation. Reuse it without
        // allocation of any GPU layer or reading any packed D32 bodies.
        let layout = AtlasLayout::new(128, 3, 1, self.layer_bytes)
            .ok_or("invalid packed projection layout")?;
        let mut slots = TileAtlas::new(self.grid.clone(), layout, self.staging_bytes)
            .ok_or("invalid packed projection slots")?;
        for &tile in &self.tiles {
            let mut remaining = Duration::ZERO;
            let stage = slots
                .reserve(
                    tile,
                    self.receiver_depth,
                    &self.coverage,
                    None,
                    &mut remaining,
                )
                .map_err(|error| format!("invalid packed projection reservation: {error:?}"))?;
            let (_, projection) = slots
                .target(&stage, &self.coverage)
                .ok_or("missing packed projection reservation")?;
            self.check_projection(tile, projection)?;
            slots.acknowledge(stage, &self.coverage, false);
        }
        Ok(())
    }

    fn check_projection(
        &self,
        tile: TileCoord,
        projection: super::tile_atlas::TileProjection,
    ) -> Status<()> {
        let entry = self
            .atlas_record
            .tile(packed(tile))
            .ok_or("missing restore projection record")?;
        if !entry.matches_projection(projection.light_depth(), projection.clip_from_world()) {
            return Err("restore projection differs from the current native reservation".into());
        }
        Ok(())
    }

    fn allocate(&self, ctx: &RenderContext, queue: &RenderQueue) -> Status<StaticTileAtlas> {
        StaticTileAtlas::new(
            ctx.render_device(),
            queue,
            self.grid.clone(),
            self.layout,
            self.staging_bytes,
        )
        .ok_or_else(|| "native restore atlas exceeds the device's texture limits".into())
    }
}

fn resident_capacity(occupied: usize, physical: u64, working: Option<u32>) -> Option<u32> {
    let occupied = u64::try_from(occupied).ok()?;
    let layers = match working {
        Some(limit) => occupied.min(physical).min(u64::from(limit)),
        None if occupied <= physical => occupied,
        None => return None,
    };
    Some(NonZeroU32::new(u32::try_from(layers).ok()?)?.get())
}

fn staging_bytes(mode: CookedShadowRestoreMode, layer: u64) -> Option<u64> {
    let buffers = match mode {
        CookedShadowRestoreMode::VerifyBitwise => 3, // Upload and two readback buffers.
        CookedShadowRestoreMode::Fenced => 1,
    };
    layer.checked_mul(buffers)?.checked_add(4)
}

fn c2_write_capacity(requested: u32, physical: u32, budget: u64, per_lease: u64) -> Option<usize> {
    let slots = u64::from(requested.min(physical)).min(budget.checked_div(per_lease)?);
    Some(usize::try_from(NonZeroU64::new(slots)?.get()).ok()?)
}

fn world_bounds(bounds: mundus_world::Bounds) -> Status<WorldBounds> {
    WorldBounds::new(bounds.min.map(f64::from), bounds.max.map(f64::from))
        .ok_or_else(|| "restore invalid packed world bounds".into())
}

fn packed(tile: TileCoord) -> PackedCoord {
    PackedCoord {
        x: tile.x,
        y: tile.y,
    }
}

struct Fill {
    plan: Plan,
    atlas: StaticTileAtlas,
    readback: Option<Readback>,
    write: DepthWrite,
    next: usize,
    read: Option<ReadLayer>,
    layer: Layer,
    last_issue: Option<u32>,
}

enum Layer {
    Idle,
    Encoded {
        encoded: EncodedTile,
        work: RestoreWork,
    },
    Mapping {
        encoded: EncodedTile,
        expected: Vec<u8>,
    },
    Fence(Option<RestoreWork>),
}

#[derive(Clone, Copy)]
struct RestoreWork {
    app_frame: u32,
    job_id: Option<u64>,
}

impl Fill {
    fn new(ctx: &RenderContext, plan: Plan, atlas: StaticTileAtlas) -> Status<Self> {
        let readback = if plan.mode == CookedShadowRestoreMode::VerifyBitwise {
            let map_grant =
                NonZeroU64::new(plan.layer_bytes * 2).ok_or("invalid restore readback size")?;
            Some(Readback::new(
                ctx,
                plan.layout.side(),
                plan.layer_bytes,
                map_grant,
            )?)
        } else {
            None
        };
        let write = DepthWrite::new(ctx.render_device().wgpu_device(), plan.layout.side());
        info!(
            tiles = plan.tiles.len(),
            atlas_bytes = plan.layout.bytes(),
            gpu_staging_bytes = plan.staging_bytes,
            remaining_read_bytes = plan.remaining_read,
            caster_raster_jobs = 0,
            mode = ?plan.mode,
            "offline shadow atlas restore admitted"
        );
        Ok(Self {
            plan,
            atlas,
            readback,
            write,
            next: 0,
            read: None,
            layer: Layer::Idle,
            last_issue: None,
        })
    }

    fn step(
        &mut self,
        ctx: &mut RenderContext,
        derived: &Vfs,
        app_frame: u32,
        capture: bool,
    ) -> Status<bool> {
        let tile = self.plan.tiles[self.next];
        match std::mem::replace(&mut self.layer, Layer::Idle) {
            Layer::Idle => {}
            pending @ Layer::Encoded { .. } => {
                self.layer = pending;
                return Ok(false);
            }
            Layer::Mapping { encoded, expected } => {
                let readback = self
                    .readback
                    .as_mut()
                    .ok_or("missing verification readback")?;
                self.layer = if let Some(ready) = readback.result() {
                    ready?;
                    readback.consume(|actual| {
                        if actual != expected.as_slice() {
                            return Err(
                                "restored D32 readback differs from the packed layer".into()
                            );
                        }
                        Ok(())
                    })?;
                    // The map was recorded after the depth pass on this
                    // encoder. Physical slot publication still waits its queue fence.
                    self.atlas.acknowledge_after_submit(encoded);
                    Layer::Fence(None)
                } else {
                    Layer::Mapping { encoded, expected }
                };
                return Ok(false);
            }
            Layer::Fence(work) => {
                let mut rejected = false;
                self.atlas
                    .apply_completions(&self.plan.coverage, |_, _, _, ok| rejected |= !ok);
                if rejected {
                    return Err("restored tile lost current coverage before publication".into());
                }
                let Some(layer) = self.atlas.published_tile(tile, &self.plan.coverage) else {
                    self.layer = Layer::Fence(work);
                    return Ok(false);
                };
                if let Some(work) = work {
                    info!(tile_x = tile.x, tile_y = tile.y, layer = layer.layer,
                        texture = ?self.atlas.texture_id(), job_id = ?work.job_id,
                        issued_frame = work.app_frame, fence_frame = app_frame,
                        "fenced shadow atlas layer completed");
                } else {
                    info!(tile_x = tile.x, tile_y = tile.y, layer = layer.layer,
                        texture = ?self.atlas.texture_id(), compared_words = self.plan.layer_bytes / 4,
                        "offline shadow atlas layer restored bitwise");
                }
                self.next += 1;
                if self.next == self.plan.tiles.len() {
                    return self.settled();
                }
                if work.is_none() {
                    return Ok(false);
                }
            }
        }
        self.issue(ctx, derived, app_frame, capture)?;
        Ok(false)
    }

    fn acknowledge_after_submit(&mut self) {
        self.layer = match std::mem::replace(&mut self.layer, Layer::Idle) {
            Layer::Encoded { encoded, work } => {
                self.atlas.acknowledge_after_submit(encoded);
                Layer::Fence(Some(work))
            }
            current => current,
        };
    }

    fn start_read(&mut self, derived: &Vfs, index: usize) {
        let Some(&tile) = self.plan.tiles.get(index) else {
            return;
        };
        let atlas = self.plan.atlas_record.clone();
        let vfs = derived.clone();
        let mut grant = self.plan.remaining_read;
        self.read = Some(IoTaskPool::get().spawn(async move {
            let body = atlas
                .read_tile(&vfs, packed(tile), &mut grant)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "restore tile body is missing".to_owned())?;
            Ok((body, grant))
        }));
    }

    fn issue(
        &mut self,
        ctx: &mut RenderContext,
        derived: &Vfs,
        app_frame: u32,
        capture: bool,
    ) -> Status<()> {
        if self.last_issue == Some(app_frame) {
            return Ok(());
        }
        let Some(read) = self.read.as_mut() else {
            self.start_read(derived, self.next);
            return Ok(());
        };
        let Some(data) = block_on(poll_once(read)) else {
            return Ok(());
        };
        self.read = None;
        let (body, grant) = data?;
        self.plan.remaining_read = grant;
        let tile = self.plan.tiles[self.next];
        let job_id = next_restore_job(capture && self.readback.is_none());
        let encoded = encode_native(
            &self.plan,
            &mut self.atlas,
            &self.write,
            ctx,
            tile,
            &body,
            job_id,
        )?
        .ok_or("whole-atlas restore unexpectedly exhausted its physical slots")?;
        self.last_issue = Some(app_frame);
        self.layer = if let Some(readback) = &mut self.readback {
            readback.copy(ctx, &self.atlas.sampled_layer(encoded.stage().layer()));
            Layer::Mapping {
                encoded,
                expected: body,
            }
        } else {
            info!(tile_x = tile.x, tile_y = tile.y, layer = encoded.stage().layer(),
                texture = ?self.atlas.texture_id(), app_frame, job_id = ?job_id,
                upload_bytes = self.plan.layer_bytes, depth_pixels = self.plan.layer_bytes / 4,
                "fenced shadow atlas layer encoded");
            // The current GPU upload buffer is held by the pending command
            // buffer. While its slot is fenced, only the next CPU body is read.
            drop(body);
            self.start_read(derived, self.next + 1);
            Layer::Encoded {
                encoded,
                work: RestoreWork { app_frame, job_id },
            }
        };
        Ok(())
    }

    fn settled(&self) -> Status<bool> {
        if self.atlas.settled_resident_count() != Some(self.plan.tiles.len())
            || self.plan.tiles.iter().any(|&tile| {
                self.atlas
                    .published_tile(tile, &self.plan.coverage)
                    .is_none()
            })
        {
            return Err("restored atlas lost a current completed layer".into());
        }
        Ok(true)
    }
}

fn next_restore_job(capture: bool) -> Option<u64> {
    static NEXT_JOB: AtomicU64 = AtomicU64::new(1);
    capture.then(|| NEXT_JOB.fetch_add(1, Ordering::Relaxed))
}

fn encode_native(
    plan: &Plan,
    atlas: &mut StaticTileAtlas,
    write: &DepthWrite,
    ctx: &mut RenderContext,
    tile: TileCoord,
    body: &[u8],
    job_id: Option<u64>,
) -> Status<Option<EncodedTile>> {
    let catalog = &plan.coverage;
    let mut remaining = Duration::ZERO;
    let stage = match atlas.reserve(tile, plan.receiver_depth, catalog, None, &mut remaining) {
        Ok(stage) => stage,
        Err(StageUnavailable::AtlasFull) => return Ok(None),
        Err(error) => return Err(format!("restore layer reservation: {error:?}").into()),
    };
    let projection = atlas
        .projection(&stage, catalog)
        .ok_or("restore stage lost its projection")?;
    if let Err(error) = plan.check_projection(tile, projection) {
        atlas.cancel(stage, catalog);
        return Err(error);
    }
    let group = write.bind(ctx.render_device().wgpu_device(), body);
    let recorder = job_id.and_then(|_| ctx.diagnostic_recorder());
    let span = recorder.as_ref().zip(job_id).map(|(recorder, job_id)| {
        recorder.job_time_span(ctx.command_encoder(), "shadow_atlas_restore", job_id)
    });
    let encoded = atlas.encode(ctx, &stage, catalog, None, |pass, _| {
        let pass = pass.wgpu_pass();
        pass.set_pipeline(&write.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        true
    });
    if let Some(span) = span {
        span.end(ctx.command_encoder());
    }
    encoded
        .map(Some)
        .ok_or_else(|| "restore native depth encoding was rejected".into())
}

#[cfg(test)]
mod tests {
    use super::{
        CookedShadowC2Restore, CookedShadowRestore, CookedShadowRestoreMode, CookedShadowUpload,
        c2_write_capacity, staging_bytes,
    };

    #[test]
    fn normal_room_return_reopens_only_the_current_pinned_source_and_preserves_terminal_failure() {
        use super::{Owner, Phase, Restore};
        use bevy::prelude::World;
        use mundus_vfs::{Mount, Vfs};
        use mundus_world::{CookOptions, PlacementPages, WORLD_INDEX_KEY, WorldIndex};
        use std::{fs, path::Path, sync::Arc};

        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage");
        let source = Vfs::new(vec![
            Mount::loose(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab"))
                .unwrap(),
        ]);
        CookOptions {
            placement_pages: true,
        }
        .cook_to(
            |key| source.read(key),
            |key, bytes| {
                let path = stage.join(key);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, bytes)
            },
            |_, _| Ok(()),
        )
        .unwrap();
        let packed = temp.path().join("packed");
        mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&stage).unwrap()]), &packed).unwrap();
        let vfs = Vfs::new(vec![Mount::packed(&packed).unwrap()]);
        let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
        let pages = |vfs: &Vfs| {
            Arc::new(PlacementPages::read(vfs, world.clone(), &world.spawn.space).unwrap())
        };
        let mut ecs = World::new();
        let owner = Owner {
            eye: ecs.spawn_empty().id(),
            root: ecs.spawn_empty().id(),
            sun: ecs.spawn_empty().id(),
            placements: pages(&vfs),
        };

        let config = serde_json::from_value(serde_json::json!({
            "pack": "sidecar", "catalog_bytes": 1024, "read_bytes": 8192, "staging_bytes": 1024
        }))
        .unwrap();
        let upload = serde_json::from_value(serde_json::json!({
            "texel_meters":4.0,"tile_links":64,"packet_bytes":1024,"gpu_bytes":32768,
            "upload_write_bytes":256,"upload_write_bound_us":10,"upload_in_flight_bytes":1024,"upload_budget_us":10
        })).unwrap();
        let mut restore = Restore {
            storage: None,
            config,
            upload,
            derived: Vfs::new(Vec::new()),
            input: [0; 32],
            world: world.id.clone(),
            space: world.spawn.space.clone(),
            owner: None,
            session: Some(Default::default()),
            c2_views: [None, None],
            c2_mirror_table_bytes: None,
            pin: None,
            phase: Phase::Waiting,
            outcome: Default::default(),
        };
        restore.set_owner(Some(owner.clone()));
        restore.session.as_mut().unwrap().origin = Some(owner.placements.clone());
        restore.set_owner(None);
        assert!(restore.owner.is_none());
        let reopened = Owner {
            root: ecs.spawn_empty().id(),
            placements: pages(&vfs),
            ..owner.clone()
        };
        assert!(!Arc::ptr_eq(&reopened.placements, &owner.placements));
        restore.set_owner(Some(reopened.clone()));
        assert!(restore.owner.as_ref() == Some(&reopened));

        let other_mount = Vfs::new(vec![Mount::packed(&packed).unwrap()]);
        let alternate = Owner {
            placements: pages(&other_mount),
            ..reopened.clone()
        };
        restore.set_owner(Some(alternate.clone()));
        restore.set_owner(Some(alternate));
        assert!(restore.owner.is_none());
        restore.set_owner(Some(owner.clone()));
        assert!(restore.owner.as_ref() == Some(&owner));
        restore.fail("permanently invalid body".into());
        restore.set_owner(None);
        restore.set_owner(Some(reopened));
        assert!(restore.owner.is_none() && matches!(restore.phase, Phase::Failed));
    }

    #[test]
    fn physical_array_grants_preserve_stock_headroom_and_wait_for_the_fence() {
        use super::{AtlasLayout, ShadowMemory};
        use crate::memory::{self, BackingKind, Consumer, Memory};
        let mut app = bevy::app::App::new();
        let (texture, _) = memory::install(&mut app, Default::default());
        let shadow = ShadowMemory(
            app.world()
                .resource::<Memory>()
                .account(Consumer::Shadow, BackingKind::Dedicated),
        );
        let c3 = AtlasLayout::new(128, 3, 12, u64::MAX).unwrap();
        let c2 = AtlasLayout::new(128, 3, 5, u64::MAX).unwrap();
        let free = texture.free();
        let mut coarse = shadow.reserve(c3).unwrap();
        coarse.confirm_upload(0, 0);
        let occupied = texture.reserve(texture.free() - c2.bytes() + 1).unwrap();
        assert!(shadow.reserve(c2).is_none());
        drop(occupied);
        let mut fine = shadow.reserve(c2).unwrap();
        fine.confirm_upload(0, 0);
        assert_eq!(texture.free(), free - c3.bytes() - c2.bytes());

        // One more byte of required coverage selects the entire optional C2
        // array. The retire mark covers the deficit, but grants still wait
        // for its submitted reader and writer fence.
        let need = texture.free() + 1;
        texture.set_coverage_need(Some(need));
        assert_eq!(shadow.0.pressure(), 1);
        fine.retire();
        assert_eq!(shadow.0.pressure(), 0);
        assert!(texture.reserve_coverage(need).is_none());
        drop(fine);
        assert!(texture.reserve_coverage(need).is_some());
        assert_eq!(texture.free(), free - c3.bytes());
        drop(coarse);
    }

    #[test]
    fn simultaneous_atlases_charge_resolves_for_each_admitted_view() {
        let mut c3: CookedShadowRestore = serde_json::from_value(serde_json::json!({
            "pack": "c3", "catalog_bytes": 512, "read_bytes": 8192, "staging_bytes": 1000,
            "mode": "fenced"
        }))
        .unwrap();
        let mut c2: CookedShadowC2Restore = serde_json::from_value(serde_json::json!({
            "source": {
                "pack": "c2", "catalog_bytes": 512, "read_bytes": 8192, "staging_bytes": 1000,
                "mode": "fenced", "c2_resident_layers": 3
            },
            "texel_meters": 1.0,
            "atlas_bytes": 6000
        }))
        .unwrap();
        let upload: CookedShadowUpload = serde_json::from_value(serde_json::json!({
            "texel_meters": 4.0, "tile_links": 64, "packet_bytes": 1000, "gpu_bytes": 12912,
            "upload_write_bytes": 256, "upload_write_bound_us": 10, "upload_in_flight_bytes": 1024,
            "upload_budget_us": 10,
            "raster": {
                "atlas_bytes": 4000, "staging_bytes": 1000, "update_budget_us": 100,
                "fixed_ns": 100, "ns_per_index": 1.0, "planning_budget_us": 100,
                "receiver": {
                    "early_complete_c3": true, "overlay_bytes": 1, "table_bytes": 224,
                    "membership_budget_us": 1, "prepare_budget_us": 1, "overlay_budget_us": 1
                }
            }
        }))
        .unwrap();
        let (first, second) = c2.partition(&c3, upload).unwrap();
        assert_eq!(first.gpu_bytes.get(), 5608);
        assert_eq!(second.gpu_bytes.get(), 7000);
        assert!(second.raster.unwrap().receiver.is_none());
        assert!(!c2.linked_mirror);
        c2.linked_mirror = true;
        assert!(c2.partition(&c3, upload).is_none());
        let expanded_budget = CookedShadowUpload {
            gpu_bytes: std::num::NonZeroU32::new(13216).unwrap(),
            ..upload
        };
        let (first, second) = c2.partition(&c3, expanded_budget).unwrap();
        assert_eq!(first.gpu_bytes.get(), 5608);
        assert_eq!(second.gpu_bytes.get(), 7000);
        assert_eq!(second.raster.unwrap().atlas_bytes.get(), 6000);
        c2.linked_mirror = false;
        c3.staging_bytes = std::num::NonZeroU64::new(1001).unwrap();
        assert!(c2.partition(&c3, upload).is_none());
    }

    #[test]
    fn restore_mode_only_reserves_the_buffers_it_uses() {
        let legacy = serde_json::json!({
            "pack": "derived",
            "catalog_bytes": 131072,
            "read_bytes": 8388608,
            "staging_bytes": 262144,
        });
        let config: CookedShadowRestore = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(config.mode, CookedShadowRestoreMode::VerifyBitwise);
        assert_eq!(staging_bytes(config.mode, 71_824), Some(215_476));

        let mut fenced = legacy;
        fenced["mode"] = serde_json::json!("fenced");
        let config: CookedShadowRestore = serde_json::from_value(fenced).unwrap();
        assert_eq!(config.mode, CookedShadowRestoreMode::Fenced);
        assert_eq!(staging_bytes(config.mode, 71_824), Some(71_828));
        assert_eq!(staging_bytes(config.mode, u64::MAX), None);
    }

    #[test]
    fn c2_overlap_is_bounded_by_the_actual_staging_and_layer_grants() {
        let per_lease = staging_bytes(CookedShadowRestoreMode::Fenced, 71_824).unwrap();
        assert_eq!(c2_write_capacity(1, 256, 262_144, per_lease), Some(1));
        assert_eq!(c2_write_capacity(3, 256, 262_144, per_lease), Some(3));
        assert_eq!(c2_write_capacity(9, 256, 262_144, per_lease), Some(3));
        assert_eq!(c2_write_capacity(3, 2, 262_144, per_lease), Some(2));
        assert_eq!(
            c2_write_capacity(3, 256, 2 * per_lease - 1, per_lease),
            Some(1)
        );
        assert_eq!(c2_write_capacity(3, 256, per_lease - 1, per_lease), None);
    }

    #[test]
    fn catalog_count_and_gpu_resident_working_set_have_independent_limits() {
        use super::resident_capacity;

        assert_eq!(resident_capacity(1667, 256, None), None);
        assert_eq!(resident_capacity(1667, 256, Some(256)), Some(256));
        assert_eq!(resident_capacity(1667, 216, Some(256)), Some(216));
        assert_eq!(resident_capacity(17, 256, Some(256)), Some(17));
        assert_eq!(resident_capacity(1667, 0, Some(256)), None);
    }

    #[test]
    fn depth_write_shader_validates() {
        use wgpu::naga::{
            front::wgsl,
            valid::{Capabilities, ValidationFlags, Validator},
        };
        let module = wgsl::parse_str(include_str!("tile_restore.wgsl")).unwrap();
        Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(&module)
            .unwrap();
    }
}

struct DepthWrite {
    pipeline: wgpu::RenderPipeline,
    side: wgpu::Buffer,
}

impl DepthWrite {
    fn new(device: &wgpu::Device, side: u32) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("offline D32 shadow atlas restore"),
            source: wgpu::ShaderSource::Wgsl(include_str!("tile_restore.wgsl").into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("offline D32 shadow atlas restore"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: Default::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("restore"),
                compilation_options: Default::default(),
                targets: &[],
            }),
            multiview_mask: None,
            cache: None,
        });
        let side = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("offline D32 shadow atlas restore side"),
            contents: &side.to_le_bytes(),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        Self { pipeline, side }
    }

    fn bind(&self, device: &wgpu::Device, bytes: &[u8]) -> wgpu::BindGroup {
        let body = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("offline D32 shadow atlas restore body"),
            contents: bytes,
            usage: wgpu::BufferUsages::STORAGE,
        });
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("offline D32 shadow atlas restore layer"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: body.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.side.as_entire_binding(),
                },
            ],
        })
    }
}
