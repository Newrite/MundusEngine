//! Offline physical atlas restore from an isolated derived pack.
use super::{
    Surface,
    tile_atlas::{AtlasLayout, LightDepthRange},
    tile_atlas_gpu::{EncodedTile, StaticTileAtlas},
    tile_coverage::{TileCoord, TileGrid, WorldBounds},
    tile_export::{Outcome, Readback, raster_policy},
    tile_pages::TilePages,
    tile_payload::{CasterAlpha, CasterGeometry, ShadowPageSource},
};
use crate::{
    Pilot,
    config::{CookedShadowRestore, CookedShadowUpload},
    stream::Stream,
};
use bevy::{
    core_pipeline::{Core3d, Core3dSystems},
    pbr::ExtractedDirectionalLight,
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp,
        renderer::{RenderContext, RenderQueue, ViewQuery},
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
use std::{error::Error, num::NonZeroU64, sync::Arc, time::Duration};
use wgpu::util::DeviceExt;

type Status<T> = Result<T, Box<dyn Error>>;
type IoResult<T> = Result<T, String>;

pub(crate) fn install(
    app: &mut App,
    config: CookedShadowRestore,
    upload: CookedShadowUpload,
    original: &Vfs,
    index: &WorldIndex,
) -> Status<Outcome> {
    if index.representation != WorldRepresentation::Cooked {
        return Err("shadow atlas restore requires a cooked immutable world".into());
    }
    let input = packed_input_stamp(original)?;
    let derived = Vfs::new(vec![Mount::packed(&config.pack)?]);
    if derived.packed_input_digest(PREFIX) != Vfs::new(Vec::new()).packed_input_digest(PREFIX) {
        return Err("shadow atlas restore pack mixes authored and derived keys".into());
    }
    let outcome = Outcome::default();
    app.sub_app_mut(RenderApp)
        .insert_resource(Restore {
            config,
            upload,
            derived,
            input,
            world: index.id.clone(),
            space: index.spawn.space.clone(),
            owner: None,
            pin: None,
            phase: Phase::Waiting,
            outcome: outcome.clone(),
        })
        .add_systems(ExtractSchedule, extract_owner)
        .add_systems(Core3d, restore.before(Core3dSystems::MainPass));
    Ok(outcome)
}

#[derive(Clone)]
struct Owner {
    eye: Entity,
    root: Entity,
    sun: Entity,
    placements: Arc<PlacementPages>,
}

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

#[derive(Resource)]
struct Restore {
    config: CookedShadowRestore,
    upload: CookedShadowUpload,
    derived: Vfs,
    input: [u8; 32],
    world: String,
    space: String,
    owner: Option<Owner>,
    pin: Option<SunPin>,
    phase: Phase,
    outcome: Outcome,
}

enum Phase {
    Waiting,
    Planning(Task<IoResult<Plan>>),
    Filling(Fill),
    // The physical texture and catalog remain owned here. No consumer is
    // connected to this standalone native proof.
    Ready {
        atlas: StaticTileAtlas,
        _coverage: TilePages<PlacementPageId>,
    },
    Failed,
}

#[allow(
    dead_code,
    reason = "early consumer integration follows native restore verification"
)]
pub(super) fn ready_receipt(
    world: &World,
    sun: Entity,
    light: &ExtractedDirectionalLight,
) -> Option<(bevy::render::render_resource::TextureId, usize)> {
    let state = world.get_resource::<Restore>()?;
    if state.owner.as_ref()?.sun != sun
        || !light.shadow_maps_enabled
        || state.pin != Some(SunPin::current(light))
    {
        return None;
    }
    let Phase::Ready { atlas, .. } = &state.phase else {
        return None;
    };
    Some((atlas.texture_id(), atlas.settled_resident_count()?))
}

fn extract_owner(
    surface: Extract<Option<Res<Surface>>>,
    pilot: Extract<Res<Pilot>>,
    stream: Extract<Res<Stream>>,
    transforms: Extract<Query<&GlobalTransform>>,
    mut state: ResMut<Restore>,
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
    if state.owner != owner && !matches!(state.phase, Phase::Waiting | Phase::Failed) {
        state.fail("restore source ownership changed".to_owned());
    }
    state.owner = owner;
}

fn restore(
    view: ViewQuery<&ExtractedView>,
    lights: Query<(&MainEntity, &ExtractedDirectionalLight)>,
    queue: Res<RenderQueue>,
    mut state: ResMut<Restore>,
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
        if state.pin.is_some() {
            state.fail("restore no longer has a current extracted sun".to_owned());
        }
        return;
    };
    if let Err(error) = state.step(&mut ctx, &queue, owner, light) {
        state.fail(error.to_string());
    }
}

impl Restore {
    fn fail(&mut self, error: String) {
        warn!(%error, "offline shadow atlas restore failed");
        self.phase = Phase::Failed;
        self.outcome.complete(Err(error));
    }

    fn step(
        &mut self,
        ctx: &mut RenderContext,
        queue: &RenderQueue,
        owner: Owner,
        light: &ExtractedDirectionalLight,
    ) -> Status<()> {
        let current = SunPin::current(light);
        if self.pin.is_some_and(|pin| pin != current) {
            return Err("restore effective sun changed".into());
        }
        let phase = std::mem::replace(&mut self.phase, Phase::Failed);
        self.phase = match phase {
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
                self.pin = Some(current);
                Phase::Planning(IoTaskPool::get().spawn(async move {
                    Plan::read(identity, grid, &derived, &config, upload, owner.placements)
                        .map_err(|error| error.to_string())
                }))
            }
            Phase::Planning(mut task) => {
                if let Some(plan) = block_on(poll_once(&mut task)) {
                    Phase::Filling(Fill::new(ctx, queue, plan?, self.config.staging_bytes)?)
                } else {
                    Phase::Planning(task)
                }
            }
            Phase::Filling(mut fill) => {
                if fill.step(ctx, &self.derived)? {
                    let id = fill.atlas.texture_id();
                    info!(texture = ?id, tiles = fill.next, layer_bytes = fill.plan.layer_bytes,
                        body_bytes = fill.next as u64 * fill.plan.layer_bytes,
                        gpu_staging_bytes = fill.plan.staging_bytes, caster_raster_jobs = 0,
                        "offline shadow atlas restored bitwise");
                    self.outcome.complete(Ok(()));
                    Phase::Ready {
                        atlas: fill.atlas,
                        _coverage: fill.plan.coverage,
                    }
                } else {
                    Phase::Filling(fill)
                }
            }
            ready => ready,
        };
        Ok(())
    }
}

struct Plan {
    atlas_record: Arc<ShadowAtlas>,
    layout: AtlasLayout,
    grid: Arc<TileGrid>,
    coverage: TilePages<PlacementPageId>,
    receiver_depth: LightDepthRange,
    tiles: Vec<TileCoord>,
    layer_bytes: u64,
    staging_bytes: u64,
    remaining_read: u64,
}

impl Plan {
    fn read(
        identity: AtlasIdentity,
        grid: Arc<TileGrid>,
        derived: &Vfs,
        config: &CookedShadowRestore,
        upload: CookedShadowUpload,
        placements: Arc<PlacementPages>,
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
        let staging_bytes = layer_bytes
            .checked_mul(3)
            .and_then(|bytes| bytes.checked_add(4))
            .filter(|bytes| *bytes <= config.staging_bytes.get())
            .ok_or(
                "restore staging grant must hold upload, two readback buffers and tile dimensions",
            )?;
        let max_atlas = u64::from(upload.gpu_bytes.get())
            .checked_sub(staging_bytes)
            .ok_or("restore staging exceeds the cooked GPU byte grant")?
            .min(u64::from(raster.atlas_bytes.get()));
        let manifest_bytes = derived.resource_len(&identity.catalog_key()?)?;
        let remaining_read = config
            .read_bytes
            .get()
            .checked_sub(manifest_bytes)
            .ok_or("restore catalog exceeds the total read grant")?;
        let atlas_record = Arc::new(ShadowAtlas::read(
            derived,
            &identity,
            CatalogGrant {
                bytes: config.catalog_bytes.get(),
                tiles: usize::try_from(max_atlas / layer_bytes)?,
            },
        )?);
        let count = atlas_record.tile_count();
        u64::try_from(count)?
            .checked_mul(layer_bytes)
            .filter(|bytes| *bytes <= remaining_read)
            .ok_or("restore layers exceed the remaining read grant")?;
        let layout = AtlasLayout::new(128, 3, u32::try_from(count)?, max_atlas)
            .ok_or("restore layers exceed the atlas byte grant")?;
        let bounds = world_bounds(placements.space().bounds)?;
        let [low, high] = grid.projected_depth(bounds)?;
        let receiver_depth = LightDepthRange::new(low - 1., high + 1.)
            .ok_or("restore has an invalid receiver range")?;
        let source = ShadowPageSource::from_pages(placements.clone())
            .map_err(|error| format!("restore caster source: {error:?}"))?;
        let mut coverage = TilePages::for_packed_depth(
            placements.pages().len(),
            u64::from(upload.tile_links.get()),
            grid.clone(),
            3,
            staging_bytes,
        );
        for page in placements.pages() {
            let mut needs_alpha = false;
            for base in &page.bases {
                let group = source
                    .caster_key(base)
                    .ok_or("restore found an unsupported caster base")?;
                if !matches!(group.geometry, CasterGeometry::Mesh(_)) {
                    return Err(
                        "restore found a non-mesh caster in the current packet catalog".into(),
                    );
                }
                needs_alpha |= matches!(group.alpha, CasterAlpha::Mask { .. });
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
        if columns.len() != count {
            return Err(
                "restore occupied tile set differs from the current packed placement descriptors"
                    .into(),
            );
        }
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
        Ok(Self {
            atlas_record,
            layout,
            grid,
            coverage,
            receiver_depth,
            tiles,
            layer_bytes,
            staging_bytes,
            remaining_read,
        })
    }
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
    readback: Readback,
    write: DepthWrite,
    next: usize,
    layer: Layer,
}

enum Layer {
    Idle,
    Reading(Task<IoResult<(Vec<u8>, u64)>>),
    Mapping {
        encoded: EncodedTile,
        expected: Vec<u8>,
    },
    Fence,
}

impl Fill {
    fn new(
        ctx: &RenderContext,
        queue: &RenderQueue,
        plan: Plan,
        staging_grant: NonZeroU64,
    ) -> Status<Self> {
        let atlas = StaticTileAtlas::new(
            ctx.render_device(),
            queue,
            plan.grid.clone(),
            plan.layout,
            staging_grant.get(),
        )
        .ok_or("native restore atlas exceeds the device's texture limits")?;
        let map_grant =
            NonZeroU64::new(plan.layer_bytes * 2).ok_or("invalid restore readback size")?;
        let readback = Readback::new(ctx, plan.layout.side(), plan.layer_bytes, map_grant)?;
        let write = DepthWrite::new(ctx.render_device().wgpu_device(), plan.layout.side());
        info!(
            tiles = plan.tiles.len(),
            atlas_bytes = plan.layout.bytes(),
            gpu_staging_bytes = plan.staging_bytes,
            remaining_read_bytes = plan.remaining_read,
            caster_raster_jobs = 0,
            "offline shadow atlas restore admitted"
        );
        Ok(Self {
            plan,
            atlas,
            readback,
            write,
            next: 0,
            layer: Layer::Idle,
        })
    }

    fn step(&mut self, ctx: &mut RenderContext, derived: &Vfs) -> Status<bool> {
        let tile = self.plan.tiles[self.next];
        self.layer = match std::mem::replace(&mut self.layer, Layer::Idle) {
            Layer::Idle => {
                let atlas = self.plan.atlas_record.clone();
                let vfs = derived.clone();
                let mut grant = self.plan.remaining_read;
                Layer::Reading(IoTaskPool::get().spawn(async move {
                    let body = atlas
                        .read_tile(&vfs, packed(tile), &mut grant)
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "restore tile body is missing".to_owned())?;
                    Ok((body, grant))
                }))
            }
            Layer::Reading(mut task) => {
                if let Some(data) = block_on(poll_once(&mut task)) {
                    let (expected, grant) = data?;
                    self.plan.remaining_read = grant;
                    let encoded = self.encode(ctx, tile, &expected)?;
                    self.readback
                        .copy(ctx, &self.atlas.sampled_layer(encoded.stage().layer()));
                    Layer::Mapping { encoded, expected }
                } else {
                    Layer::Reading(task)
                }
            }
            Layer::Mapping { encoded, expected } => {
                if let Some(ready) = self.readback.result() {
                    ready?;
                    self.readback.consume(|actual| {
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
                    Layer::Fence
                } else {
                    Layer::Mapping { encoded, expected }
                }
            }
            Layer::Fence => {
                let mut rejected = false;
                self.atlas
                    .apply_completions(&self.plan.coverage, |_, _, _, ok| rejected |= !ok);
                if rejected {
                    return Err("restored tile lost current coverage before publication".into());
                }
                let Some(layer) = self.atlas.published_tile(tile, &self.plan.coverage) else {
                    self.layer = Layer::Fence;
                    return Ok(false);
                };
                info!(tile_x = tile.x, tile_y = tile.y, layer = layer.layer,
                    texture = ?self.atlas.texture_id(), compared_words = self.plan.layer_bytes / 4,
                    "offline shadow atlas layer restored bitwise");
                self.next += 1;
                Layer::Idle
            }
        };
        if self.next < self.plan.tiles.len() {
            return Ok(false);
        }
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

    fn encode(
        &mut self,
        ctx: &mut RenderContext,
        tile: TileCoord,
        expected: &[u8],
    ) -> Status<EncodedTile> {
        let catalog = &self.plan.coverage;
        let mut gpu_charge = Duration::ZERO;
        let stage = self
            .atlas
            .reserve(
                tile,
                self.plan.receiver_depth,
                catalog,
                None,
                &mut gpu_charge,
            )
            .map_err(|error| format!("restore layer reservation: {error:?}"))?;
        let projection = self
            .atlas
            .projection(&stage, catalog)
            .ok_or("restore stage lost its projection")?;
        let entry = self
            .plan
            .atlas_record
            .tile(packed(tile))
            .ok_or("missing restore projection record")?;
        if !entry.matches_projection(projection.light_depth(), projection.clip_from_world()) {
            self.atlas.cancel(stage, catalog);
            return Err("restore projection differs from the current native reservation".into());
        }
        let group = self.write.bind(ctx.render_device().wgpu_device(), expected);
        self.atlas
            .encode(ctx, &stage, catalog, None, |pass, _| {
                let pass = pass.wgpu_pass();
                pass.set_pipeline(&self.write.pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
                true
            })
            .ok_or_else(|| "restore native depth encoding was rejected".into())
    }
}

#[cfg(test)]
mod tests {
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
