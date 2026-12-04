//! Export completed native D32 tiles, with an optional bounded GPU drain window.

use super::{
    depth_probe::{STORE, arena_mesh_variants},
    tile_atlas::ResidentTile,
    tile_atlas_gpu::StaticTileAtlas,
    tile_producer::PackedTileProducer,
    tile_runtime,
    tile_upload::CasterArena,
};
use bevy::{
    app::AppExit,
    pbr::ExtractedDirectionalLight,
    prelude::*,
    render::{RenderApp, render_resource::TextureId, renderer::RenderContext},
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::{
    NativeWorld, WorldRepresentation,
    shadow_atlas::{
        AtlasIdentity, DepthConvention, DepthFormat, PRODUCER_VERSION, RasterPolicy, ShadowAtlas,
        TileCoord, TileEntry, packed_input_stamp,
    },
};
use std::{
    error::Error,
    fs,
    io::{self, Write},
    num::{NonZeroU32, NonZeroU64},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

type Failure = Box<dyn Error>;
type Status<T> = Result<T, Failure>;
type MapSignal = Arc<Mutex<Option<Result<(), wgpu::BufferAsyncError>>>>;

pub(crate) struct Request {
    pub output: PathBuf,
    pub staging_bytes: NonZeroU64,
    pub storage_bytes: NonZeroU64,
    pub resident_layers: Option<NonZeroU32>,
}

#[derive(Clone, Default)]
pub(crate) struct Outcome(Arc<Mutex<Option<Result<(), String>>>>);

#[derive(Resource)]
pub(super) struct OfflineExport {
    outcome: Outcome,
}

impl OfflineExport {
    pub(super) fn fail(&self, reason: String) {
        self.outcome.complete(Err(reason));
    }
}

impl Outcome {
    pub(crate) fn finish(&self, incomplete: &str) -> Result<(), String> {
        self.0
            .lock()
            .expect("shadow atlas export outcome")
            .take()
            .ok_or_else(|| incomplete.to_owned())?
    }

    pub(super) fn complete(&self, result: Result<(), String>) {
        *self.0.lock().expect("shadow atlas outcome") = Some(result);
    }
}

#[derive(Resource)]
pub(super) struct Export {
    request: Request,
    world: String,
    space: String,
    packed_input: [u8; 32],
    outcome: Outcome,
    capture: Option<Capture>,
    finished: bool,
}

pub(crate) fn install(
    app: &mut App,
    request: Request,
    vfs: &Vfs,
    index: &NativeWorld,
) -> Status<Outcome> {
    if index.representation != WorldRepresentation::Cooked {
        return Err("shadow atlas export requires a cooked world".into());
    }
    require_fresh_output(&request.output)?;
    if !arena_mesh_variants().is_empty() {
        return Err(
            "offline shadow atlas export requires the ordinary full-detail caster arena".into(),
        );
    }
    let parent = output_parent(&request.output);
    if !parent.is_dir() || request.output.file_name().is_none() {
        return Err("shadow atlas export requires an existing parent directory".into());
    }
    let outcome = Outcome::default();
    if request.resident_layers.is_some() {
        app.insert_resource(OfflineExport {
            outcome: outcome.clone(),
        })
        .add_systems(Update, exit_after_export);
    }
    let render = app.sub_app_mut(RenderApp);
    render.insert_resource(Export {
        request,
        world: index.id.clone(),
        space: index.spawn.space.clone(),
        packed_input: packed_input_stamp(vfs)?,
        outcome: outcome.clone(),
        capture: None,
        finished: false,
    });
    tile_runtime::install_export(render);
    Ok(outcome)
}

fn exit_after_export(export: Res<OfflineExport>, mut exit: MessageWriter<AppExit>) {
    let result = export
        .outcome
        .0
        .lock()
        .expect("shadow atlas export outcome");
    if let Some(result) = result.as_ref() {
        exit.write(if result.is_ok() {
            AppExit::Success
        } else {
            AppExit::error()
        });
    }
}

impl Export {
    pub(super) fn resident_layers(&self) -> Option<NonZeroU32> {
        self.request.resident_layers
    }

    pub(super) fn readback_bytes(&self) -> u64 {
        self.resident_layers()
            .map_or(0, |_| self.request.staging_bytes.get())
    }

    pub(super) fn raster_admission_failed(&mut self) {
        if self.resident_layers().is_some() && !self.finished {
            self.complete(Err("the offline atlas raster could not be admitted".into()));
        }
    }

    pub(super) fn stale(&mut self) {
        if self.capture.is_some() && !self.finished {
            self.complete(Err(
                "shadow atlas source or sun changed during export".into()
            ));
        }
    }

    fn complete(&mut self, result: Status<()>) {
        if let Err(error) = &result {
            warn!(%error, "offline shadow atlas export failed");
        }
        self.finished = true;
        self.capture = None;
        self.outcome
            .complete(result.map_err(|error| error.to_string()));
    }

    pub(super) fn step(
        &mut self,
        ctx: &mut RenderContext,
        producer: &mut PackedTileProducer,
        arena: &CasterArena,
        light: &ExtractedDirectionalLight,
    ) {
        if self.finished {
            return;
        }
        match self.update(ctx, producer, arena, light) {
            Ok(true) => self.complete(Ok(())),
            Ok(false) => {}
            Err(err) => self.complete(Err(err)),
        }
    }

    fn update(
        &mut self,
        ctx: &mut RenderContext,
        producer: &mut PackedTileProducer,
        arena: &CasterArena,
        light: &ExtractedDirectionalLight,
    ) -> Status<bool> {
        let Some(atlas) = producer.atlas_for_export().transpose()? else {
            self.stale();
            return Ok(false);
        };
        if self.space != arena.source.placements().space().id {
            return Err("shadow atlas export left the original world space".into());
        }
        let rays = (light.transform.rotation() * Vec3::NEG_Z)
            .to_array()
            .map(f32::to_bits);
        let source = producer.identity();
        if self.capture.is_none() {
            let (source_vfs, source_world) = arena.source.placements().source();
            let packed_input = packed_input_stamp(source_vfs)?;
            if packed_input != self.packed_input || source_world.id != self.world {
                return Err(
                    "shadow atlas arena does not belong to the original packed world inputs".into(),
                );
            }
            let identity = AtlasIdentity {
                packed_input,
                world: self.world.clone(),
                space: self.space.clone(),
                raster_sun_bits: rays,
                grid: atlas
                    .export_grid()
                    .ok_or("unsupported native export grid")?,
                policy: raster_policy(light),
                depth_format: DepthFormat::D32FloatLe,
                depth_convention: DepthConvention::ReverseZ,
                producer_version: PRODUCER_VERSION,
            };
            self.capture = Some(Capture::new(
                ctx,
                &self.request,
                identity,
                source,
                light_bias(light),
                atlas,
                arena,
            )?);
        }
        let capture = self.capture.as_mut().expect("active shadow atlas export");
        if capture.source != source
            || capture.identity.raster_sun_bits != rays
            || capture.light_bias != light_bias(light)
        {
            return Err("shadow atlas source or sun changed during export".into());
        }
        if self.request.resident_layers.is_some() {
            capture.drain(ctx, &self.request, producer, arena)
        } else {
            capture.step(ctx, &self.request, atlas, arena)
        }
    }
}

struct Capture {
    identity: AtlasIdentity,
    source: (u64, TextureId),
    light_bias: [u32; 2],
    layers: Vec<ResidentTile>,
    layer_count: usize,
    entries: Vec<TileEntry>,
    loose: Arc<tempfile::TempDir>,
    readback: Readback,
    body_bytes: u64,
    drain: Drain,
}

#[derive(Default)]
enum Drain {
    #[default]
    Waiting,
    Mapping(ResidentTile),
    Writing(ResidentTile, Task<Result<TileEntry, String>>),
}

impl Capture {
    fn new(
        ctx: &RenderContext,
        request: &Request,
        identity: AtlasIdentity,
        source: (u64, TextureId),
        light_bias: [u32; 2],
        atlas: &StaticTileAtlas,
        arena: &CasterArena,
    ) -> Status<Self> {
        let catalog = arena.payloads.coverage();
        let columns = catalog
            .nonempty_columns()
            .ok_or("open caster coverage during export")?;
        let count = columns.len();
        let rolling = request.resident_layers.is_some();
        if count == 0 || (!rolling && atlas.settled_resident_count() != Some(count)) {
            return Err(
                "shadow atlas export requires every nonempty column to be published".into(),
            );
        }
        let side = identity.grid.layer_side()?;
        let layer_bytes = identity.grid.body_bytes()?;
        let body_bytes = layer_bytes
            .checked_mul(u64::try_from(count)?)
            .ok_or("shadow atlas export byte overflow")?;
        check_storage(body_bytes, request.storage_bytes)?;
        let layers = if rolling {
            Vec::new()
        } else {
            columns
                .map(|tile| {
                    atlas
                        .published_tile(tile, catalog)
                        .ok_or("a requested shadow tile has no current GPU completion")
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        identity.catalog_key()?;
        let readback = Readback::new(ctx, side, layer_bytes, request.staging_bytes)?;
        let loose = Arc::new(tempfile::tempdir_in(output_parent(&request.output))?);
        info!(
            ?source,
            tiles = count,
            body_bytes,
            staging_bytes = layer_bytes * 2,
            rolling,
            "offline shadow atlas export started"
        );
        Ok(Self {
            identity,
            source,
            light_bias,
            layers,
            layer_count: count,
            entries: Vec::with_capacity(count),
            loose,
            readback,
            body_bytes,
            drain: Drain::default(),
        })
    }

    fn step(
        &mut self,
        ctx: &mut RenderContext,
        request: &Request,
        atlas: &StaticTileAtlas,
        arena: &CasterArena,
    ) -> Status<bool> {
        let layer = self.layers[self.entries.len()];
        self.check_layer(atlas, arena, layer)?;
        if !self.readback.pending {
            self.readback.copy(ctx, &atlas.sampled_layer(layer.layer));
            return Ok(false);
        }
        let ready = self
            .readback
            .signal
            .lock()
            .expect("shadow atlas map status")
            .take();
        let Some(ready) = ready else { return Ok(false) };
        ready?;
        let coord = TileCoord {
            x: layer.tile.x,
            y: layer.tile.y,
        };
        let entry = self.readback.consume(|bytes| {
            let entry = self.identity.tile_entry(
                coord,
                layer.projection.light_depth(),
                layer.projection.clip_from_world(),
                bytes,
            )?;
            put(self.loose.path(), &self.identity.tile_key(coord)?, bytes)?;
            Ok(entry)
        })?;
        info!(
            tile_x = coord.x,
            tile_y = coord.y,
            layer = layer.layer,
            source = ?self.source,
            body_bytes = entry.body_bytes,
            body_blake3 = %blake3::Hash::from_bytes(entry.body_blake3).to_hex(),
            "offline shadow atlas layer exported"
        );
        self.entries.push(entry);
        if self.entries.len() < self.layers.len() {
            return Ok(false);
        }
        for &layer in &self.layers {
            self.check_layer(atlas, arena, layer)?;
        }
        self.publish(request)
    }

    fn drain(
        &mut self,
        ctx: &mut RenderContext,
        request: &Request,
        producer: &mut PackedTileProducer,
        arena: &CasterArena,
    ) -> Status<bool> {
        // Keep the queue's head and its physical slot until mapped GPU reads
        // have completed and the bytes are durable in the temporary pack.
        let next = producer.next_export_tile(arena)?;
        self.drain = match std::mem::take(&mut self.drain) {
            Drain::Waiting => {
                let Some(layer) = next else { return Ok(false) };
                let atlas = producer
                    .atlas_for_export()
                    .ok_or("streaming shadow atlas unavailable")??;
                self.readback.copy(ctx, &atlas.sampled_layer(layer.layer));
                Drain::Mapping(layer)
            }
            Drain::Mapping(layer) => {
                require_drained_layer(layer, next)?;
                if let Some(result) = self.readback.result() {
                    result?;
                    let bytes = self.readback.consume(|bytes| Ok(bytes.to_vec()))?;
                    let identity = self.identity.clone();
                    let loose = self.loose.clone();
                    Drain::Writing(
                        layer,
                        IoTaskPool::get().spawn(async move {
                            persist_layer(&loose, &identity, layer, &bytes)
                                .map_err(|error| error.to_string())
                        }),
                    )
                } else {
                    Drain::Mapping(layer)
                }
            }
            Drain::Writing(layer, mut task) => {
                require_drained_layer(layer, next)?;
                let Some(entry) = block_on(poll_once(&mut task)) else {
                    self.drain = Drain::Writing(layer, task);
                    return Ok(false);
                };
                let entry = entry?;
                producer.retire_exported_tile(layer.tile)?;
                self.entries.push(entry);
                info!(
                    tile_x = layer.tile.x,
                    tile_y = layer.tile.y,
                    physical_layer = layer.layer,
                    stored = self.entries.len(),
                    catalog_layers = self.layer_count,
                    "offline shadow atlas layer durable and retired"
                );
                if self.entries.len() == self.layer_count {
                    return self.publish(request);
                }
                Drain::Waiting
            }
        };
        Ok(false)
    }

    fn check_layer(
        &self,
        atlas: &StaticTileAtlas,
        arena: &CasterArena,
        layer: ResidentTile,
    ) -> Status<()> {
        require_drained_layer(
            layer,
            atlas.published_tile(layer.tile, arena.payloads.coverage()),
        )
    }

    fn publish(&mut self, request: &Request) -> Status<bool> {
        let mut entries = std::mem::take(&mut self.entries);
        entries.sort_unstable_by_key(|entry| entry.coord);
        let count = entries.len();
        if count != self.layer_count {
            return Err("offline shadow atlas did not store the complete catalog".into());
        }
        let index_bound = entries.iter().try_fold(52_u64, |total, tile| {
            Ok::<_, Failure>(
                total
                    .checked_add(pack_index_bytes(
                        &self.identity.tile_key(tile.coord)?,
                        tile.body_bytes,
                    )?)
                    .ok_or("shadow atlas index byte overflow")?,
            )
        })?;
        let catalog =
            ShadowAtlas::new(self.identity.clone(), entries, self.layer_count)?.to_bytes()?;
        let key = self.identity.catalog_key()?;
        let total = u64::try_from(catalog.len())?
            .checked_add(self.body_bytes)
            .ok_or("shadow atlas export byte overflow")?;
        let index = index_bound
            .checked_add(pack_index_bytes(&key, catalog.len() as u64)?)
            .ok_or("shadow atlas index byte overflow")?;
        check_storage_with_index(total, index, request.storage_bytes)?;
        put(self.loose.path(), &key, &catalog)?;
        let stats = publish_new_pack(self.loose.path(), &request.output)?;
        info!(tiles = count, body_bytes = self.body_bytes, packed_bytes = stats.written_bytes,
            peak_storage_bytes_bound = total * 2 + index,
            source = ?self.source, path = %request.output.display(), "offline shadow atlas export published");
        Ok(true)
    }
}

fn require_drained_layer(expected: ResidentTile, current: Option<ResidentTile>) -> Status<()> {
    if current.is_none_or(|current| {
        current.tile != expected.tile
            || current.layer != expected.layer
            || current.projection.light_depth().map(f64::to_bits)
                != expected.projection.light_depth().map(f64::to_bits)
            || current.projection.clip_from_world().map(f32::to_bits)
                != expected.projection.clip_from_world().map(f32::to_bits)
    }) {
        return Err("a completed shadow tile changed or lost its current physical lease".into());
    }
    Ok(())
}

fn persist_layer(
    loose: &tempfile::TempDir,
    identity: &AtlasIdentity,
    layer: ResidentTile,
    bytes: &[u8],
) -> Status<TileEntry> {
    let coordinate = TileCoord {
        x: layer.tile.x,
        y: layer.tile.y,
    };
    let entry = identity.tile_entry(
        coordinate,
        layer.projection.light_depth(),
        layer.projection.clip_from_world(),
        bytes,
    )?;
    put_durable(loose.path(), &identity.tile_key(coordinate)?, bytes)?;
    Ok(entry)
}

pub(super) struct Readback {
    side: u32,
    layer_bytes: u64,
    pipeline: wgpu::ComputePipeline,
    output: wgpu::Buffer,
    mapped: wgpu::Buffer,
    signal: MapSignal,
    pending: bool,
}

impl Readback {
    pub(super) fn new(
        ctx: &RenderContext,
        side: u32,
        layer_bytes: u64,
        grant: NonZeroU64,
    ) -> Status<Self> {
        let limits = ctx.render_device().limits();
        check_staging(layer_bytes, grant)?;
        if layer_bytes
            > limits
                .max_buffer_size
                .min(u64::from(limits.max_storage_buffer_binding_size))
            || side.div_ceil(8) > limits.max_compute_workgroups_per_dimension
        {
            return Err("shadow atlas export layer exceeds the device readback limits".into());
        }
        let device = ctx.render_device().wgpu_device();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("offline shadow tile D32 readback"),
            source: wgpu::ShaderSource::Wgsl(STORE.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("offline shadow tile D32 readback"),
            layout: None,
            module: &shader,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: layer_bytes,
                usage,
                mapped_at_creation: false,
            })
        };
        Ok(Self {
            side,
            layer_bytes,
            pipeline,
            output: buffer(
                "offline shadow tile D32 output",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            ),
            mapped: buffer(
                "offline shadow tile D32 staging",
                wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            ),
            signal: MapSignal::default(),
            pending: false,
        })
    }

    pub(super) fn copy(&mut self, ctx: &mut RenderContext, view: &wgpu::TextureView) {
        let device = ctx.render_device().wgpu_device();
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("offline shadow tile D32 readback"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.output.as_entire_binding(),
                },
            ],
        });
        let encoder = ctx.command_encoder();
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("offline shadow tile D32 readback"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(self.side.div_ceil(8), self.side.div_ceil(8), 1);
        }
        encoder.copy_buffer_to_buffer(&self.output, 0, &self.mapped, 0, self.layer_bytes);
        let signal = self.signal.clone();
        encoder.map_buffer_on_submit(&self.mapped, wgpu::MapMode::Read, .., move |result| {
            *signal.lock().expect("shadow atlas map status") = Some(result);
        });
        self.pending = true;
    }

    pub(super) fn result(&self) -> Option<Result<(), wgpu::BufferAsyncError>> {
        self.signal.lock().expect("shadow atlas map status").take()
    }

    pub(super) fn consume<T>(&mut self, read: impl FnOnce(&[u8]) -> Status<T>) -> Status<T> {
        let view = self.mapped.slice(..).get_mapped_range()?;
        let result = read(&view);
        drop(view);
        self.mapped.unmap();
        self.pending = false;
        result
    }
}

fn output_parent(output: &Path) -> &Path {
    output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn check_staging(layer: u64, grant: NonZeroU64) -> Status<()> {
    if layer.checked_mul(2).is_none_or(|bytes| bytes > grant.get()) {
        return Err(
            "shadow atlas export staging grant cannot hold one layer and its mapped copy".into(),
        );
    }
    Ok(())
}

fn check_storage(payload: u64, grant: NonZeroU64) -> Status<()> {
    check_storage_with_index(payload, 0, grant)
}

fn check_storage_with_index(payload: u64, index: u64, grant: NonZeroU64) -> Status<()> {
    if payload
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(index))
        .is_none_or(|bytes| bytes > grant.get())
    {
        return Err(
            "shadow atlas export storage grant cannot hold the loose and packed bytes".into(),
        );
    }
    Ok(())
}

// Current VFS v1 index: key length, key, shard/offset/length/digest, and at
// most one digest per 64 KiB integrity block. The catalog header/footer are
// charged once by the caller.
fn pack_index_bytes(key: &str, len: u64) -> Status<u64> {
    let block = 64 * 1024;
    Ok(len
        .div_ceil(block)
        .checked_mul(32)
        .and_then(|bytes| bytes.checked_add(82 + key.len() as u64))
        .ok_or("shadow atlas export index entry size overflow")?)
}

fn put(root: &Path, key: &str, data: &[u8]) -> Status<()> {
    let path = root.join(key);
    fs::create_dir_all(path.parent().ok_or("missing shadow atlas output parent")?)?;
    fs::write(path, data)?;
    Ok(())
}

fn put_durable(root: &Path, key: &str, data: &[u8]) -> Status<()> {
    let path = root.join(key);
    fs::create_dir_all(path.parent().ok_or("missing shadow tile directory")?)?;
    let mut file = fs::File::create_new(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

fn publish_new_pack(input: &Path, output: &Path) -> Status<mundus_vfs::PublishStats> {
    require_fresh_output(output)?;
    let loose = Vfs::new(vec![Mount::loose(input)?]);
    let stage = tempfile::tempdir_in(output_parent(output))?;
    let packed = stage.path().join("packed");
    let stats = publish(&loose, &packed)?;
    require_fresh_output(output)?;
    fs::rename(packed, output)?;
    Ok(stats)
}

fn require_fresh_output(output: &Path) -> io::Result<()> {
    match fs::symlink_metadata(output) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "shadow atlas export output already exists: {}",
                output.display()
            ),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn light_bias(light: &ExtractedDirectionalLight) -> [u32; 2] {
    [
        light.shadow_depth_bias.to_bits(),
        light.shadow_normal_bias.to_bits(),
    ]
}

pub(super) fn raster_policy(light: &ExtractedDirectionalLight) -> RasterPolicy {
    fn hash(domain: &str, inputs: &[&[u8]]) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key(domain);
        for bytes in inputs {
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        *hash.finalize().as_bytes()
    }
    RasterPolicy {
        caster_lod: hash(
            "mundus.shadow-atlas/whole-static-caster-lod0/v1",
            &[
                policy_source(include_str!("tile_payload.rs")).as_bytes(),
                policy_source(include_str!("tile_arena.rs")).as_bytes(),
                policy_source(include_str!("tile_geometry.rs")).as_bytes(),
                policy_source(include_str!("tile_draws.rs")).as_bytes(),
                policy_source(include_str!("tile_pages.rs")).as_bytes(),
                policy_source(include_str!("../../../../mundus-world/src/mesh.rs")).as_bytes(),
                policy_source(include_str!(
                    "../../../../mundus-world/src/placement_pages.rs"
                ))
                .as_bytes(),
            ],
        ),
        alpha_sampling: hash(
            "mundus.shadow-atlas/full-alpha-chain-linear-sampler/v1",
            &[
                policy_source(include_str!("tile_upload.rs")).as_bytes(),
                policy_source(include_str!("tile_transfer.rs")).as_bytes(),
                policy_source(include_str!("tile_producer.rs")).as_bytes(),
                policy_source(include_str!("tile_raster.wgsl")).as_bytes(),
                policy_source(include_str!("../../../../mundus-world/src/texture.rs")).as_bytes(),
            ],
        ),
        raster_and_receiver: hash(
            "mundus.shadow-atlas/native-reverse-z-raster-and-receiver/v1",
            &[
                policy_source(include_str!("tile_pipeline.rs")).as_bytes(),
                policy_source(include_str!("tile_raster.wgsl")).as_bytes(),
                policy_source(include_str!("tile_compact.wgsl")).as_bytes(),
                policy_source(include_str!("tile_atlas.rs")).as_bytes(),
                policy_source(include_str!("tile_atlas_gpu.rs")).as_bytes(),
                policy_source(include_str!("tile_coverage.rs")).as_bytes(),
                policy_source(include_str!("tile_receiver.rs")).as_bytes(),
                policy_source(include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../vendor/bevy_pbr/src/render/static_sun_tiles.wesl"
                )))
                .as_bytes(),
                &light.shadow_depth_bias.to_bits().to_le_bytes(),
                &light.shadow_normal_bias.to_bits().to_le_bytes(),
            ],
        ),
    }
}

// The compiled text recipe uses LF independently of Git checkout settings.
// Authored asset digests and every other input still use the exact bytes.
fn policy_source(text: &str) -> String {
    text.replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_recipe_bytes_match_across_checkout_line_endings() {
        let lf = "input\nshader\n";
        let crlf = "input\r\nshader\r\n";
        assert_eq!(policy_source(crlf), lf);
        assert_eq!(policy_source(lf), lf);
        assert_eq!(policy_source("bare\rcharacter\r\n"), "bare\rcharacter\n");
    }

    #[test]
    fn storage_and_readback_grants_are_independent_and_checked_for_overflow() {
        let bytes = |n| NonZeroU64::new(n).unwrap();
        assert!(check_staging(71_824, bytes(143_648)).is_ok());
        assert!(check_staging(71_824, bytes(143_647)).is_err());
        assert!(check_staging(u64::MAX, bytes(u64::MAX)).is_err());
        let index = pack_index_bytes("shadow-atlas/capture/tile.d32", 71_824).unwrap() + 52;
        assert!(check_storage_with_index(71_824, index, bytes(143_648 + index)).is_ok());
        assert!(check_storage_with_index(71_824, index, bytes(143_647 + index)).is_err());
    }

    #[test]
    fn durable_layer_does_not_replace_an_already_completed_coordinate() {
        let temp = tempfile::tempdir().unwrap();
        let key = "shadow-atlas/export/tiles/13_-8.d32";
        put_durable(temp.path(), key, &[1, 2, 3, 4]).unwrap();
        assert!(put_durable(temp.path(), key, &[0, 0, 0, 0]).is_err());
        assert_eq!(fs::read(temp.path().join(key)).unwrap(), [1, 2, 3, 4]);
    }

    #[test]
    fn publication_creates_new_pack_and_preserves_an_existing_output() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let output = temp.path().join("derived");
        let key = "shadow-atlas/native/tile.d32";
        put(&source, key, &[1, 2, 3, 4]).unwrap();
        publish_new_pack(&source, &output).unwrap();
        put(&source, key, &[9; 4]).unwrap();
        assert!(publish_new_pack(&source, &output).is_err());
        let vfs = Vfs::new(vec![Mount::packed(&output).unwrap()]);
        assert_eq!(vfs.read(key).unwrap(), [1, 2, 3, 4]);
    }

    #[test]
    fn failed_pack_publish_leaves_the_requested_path_free_for_retry() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let output = temp.path().join("derived");
        let key = "shadow-atlas/native/tile.d32";
        let invalid = source.join("not a vfs key");
        put(&source, key, &[1, 2, 3, 4]).unwrap();
        fs::write(&invalid, b"invalid").unwrap();

        assert!(publish_new_pack(&source, &output).is_err());
        assert!(!output.try_exists().unwrap());
        fs::remove_file(invalid).unwrap();
        publish_new_pack(&source, &output).unwrap();
        let vfs = Vfs::new(vec![Mount::packed(&output).unwrap()]);
        assert_eq!(vfs.read(key).unwrap(), [1, 2, 3, 4]);
    }
}
