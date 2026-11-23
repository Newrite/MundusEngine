//! Complete fixed-sun authored depth, selected before stock C3 queueing.

use super::{
    super::{
        tile_coverage::WorldBounds,
        tile_payload::{CasterGeometry, PreparedShadowPage},
        tile_receiver::ReceiverTable,
        tile_upload::CasterArena,
    },
    Upload,
};
use crate::{
    config::CookedShadowReceiver,
    geometry::MeshStream,
    stream::{CookedShadowLease, CookedShadowMember, Stream},
};
use bevy::{
    app::SubApp,
    camera::visibility::RenderLayers,
    light::NotShadowCaster,
    pbr::{
        CoveredShadowCasters, PlanarWaterCapture, PlanarWaterReceiver, ShadowOverlayView,
        StaticMeshInstances, StaticShadowDepthGeneration, StaticShadowSeed, ViewLightEntities,
        offer_static_shadow_depth, withdraw_static_shadow_depth,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderStartup, RenderSystems,
        camera::ExtractedCamera,
        render_resource::{
            BindGroup, Buffer, BufferDescriptor, BufferUsages, RenderPipeline, TextureView,
        },
        renderer::{RenderDevice, RenderQueue},
        sync_world::{MainEntity, RenderEntity},
        view::ExtractedView,
    },
};
use mundus_world::PlacementPageId;
use std::{
    collections::BTreeMap,
    mem::size_of,
    num::{NonZeroU32, NonZeroU64},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

pub(super) fn install(render: &mut SubApp, policy: CookedShadowReceiver) {
    render
        .insert_resource(Early {
            policy,
            pipeline: None,
            resolve: [None, None],
            source: None,
            revision: None,
            room_layers: RenderLayers::none(),
            draft: None,
            ready: None,
            last_result: None,
        })
        .add_systems(RenderStartup, prepare_pipeline)
        .add_systems(ExtractSchedule, collect.after(super::extract))
        .add_systems(Render, choose.in_set(RenderSystems::PrepareViews));
}

#[derive(Resource)]
struct Early {
    policy: CookedShadowReceiver,
    pipeline: Option<RenderPipeline>,
    resolve: [Option<Resolve>; 2],
    source: Option<(u64, Entity)>,
    revision: Option<u64>,
    room_layers: RenderLayers,
    draft: Option<Draft>,
    ready: Option<Arc<CoveredShadowCasters>>,
    last_result: Option<Result<bool, &'static str>>,
}

struct Draft {
    after: Option<PlacementPageId>,
    page: Option<Page>,
    casters: CoveredShadowCasters,
    poses: u64,
    started: Instant,
}

struct Page {
    id: PlacementPageId,
    owner: Weak<CookedShadowLease>,
    offset: Option<usize>,
    groups: BTreeMap<Entity, Group>,
}

struct Group {
    render: Entity,
    slot: usize,
    members: u32,
    confirmed: u32,
    material: AssetId<StandardMaterial>,
    valid: bool,
}

type Placements = (
    &'static RenderEntity,
    &'static Mesh3d,
    &'static MeshMaterial3d<StandardMaterial>,
    &'static GlobalTransform,
    &'static ChildOf,
    &'static RenderLayers,
    Option<&'static StaticMeshInstances>,
);

fn collect(
    stream: Extract<Res<Stream>>,
    geometry: Extract<Res<MeshStream>>,
    meshes: Extract<Query<Placements, Without<NotShadowCaster>>>,
    upload: Res<Upload>,
    mut early: ResMut<Early>,
) {
    let inputs = (|| {
        let arena = upload.resident.as_ref()?;
        let scene = upload.wanted.as_ref()?;
        let eye = upload.eye?;
        let generation = upload.producer.as_ref()?.identity().0;
        let space = &scene.placements.space().id;
        let pages = stream.cooked_shadow_pages(space, scene.room, &scene.placements, eye)?;
        Some((arena, scene.room, generation, stream.layers(space), pages))
    })();
    let Some((arena, room, generation, layers, pages)) = inputs else {
        early.ready = None;
        early.revision = None;
        early.draft = None;
        return;
    };
    let revision = pages.revision();
    if early.source != Some((generation, room)) || early.revision != Some(revision) {
        early.source = Some((generation, room));
        early.revision = Some(revision);
        early.room_layers = layers;
        early.ready = None;
        early.draft = Some(Draft {
            after: None,
            page: None,
            casters: CoveredShadowCasters::default(),
            poses: 0,
            started: Instant::now(),
        });
    }
    let budget = Duration::from_micros(u64::from(early.policy.membership_budget_us.get()));
    // Bound both the pending ordered groups and the final shared hash map.
    let per_group = 3 * (size_of::<Group>() + size_of::<MainEntity>() + 2 * size_of::<Entity>());
    let limit = u64::from(upload.settings.packet_bytes.get()).saturating_sub(arena.packet_bytes())
        / per_group as u64;
    let start = Instant::now();
    let layers = early.room_layers.clone();
    let Some(draft) = &mut early.draft else {
        return;
    };
    while start.elapsed() < budget {
        if let Some(page) = &mut draft.page {
            let Some((owner, packet)) = pages
                .ready_page(page.id)
                .zip(arena.payloads.current_payload(page.id))
                .filter(|(owner, _)| page.owner.ptr_eq(&owner.lease()))
            else {
                draft.page = None;
                continue;
            };
            if let Some(offset) = page.offset {
                if let Some(member) = owner.member(offset) {
                    let remaining = limit.saturating_sub(draft.casters.len() as u64);
                    page.verify(
                        member, packet, arena, &geometry, &meshes, room, &layers, remaining,
                    );
                    page.offset = Some(offset + 1);
                } else {
                    page.offset = None;
                }
            } else if let Some((main, group)) = page.groups.pop_first() {
                if group.valid && group.confirmed == group.members {
                    if draft.casters.insert(main.into(), group.render).is_some() {
                        early.draft = None;
                        warn!("authored C3 group appears in multiple current placement pages");
                        return;
                    }
                    draft.poses += u64::from(group.members);
                }
            } else {
                draft.page = None;
            }
        } else if let Some(id) = pages.next_page(draft.after) {
            draft.after = Some(id);
            draft.page = pages.ready_page(id).map(|page| Page {
                id,
                owner: page.lease(),
                offset: Some(0),
                groups: BTreeMap::new(),
            });
        } else {
            let mut draft = early
                .draft
                .take()
                .expect("complete authored C3 member scan");
            if pages.revision() == revision && !draft.casters.is_empty() {
                let casters = std::mem::take(&mut draft.casters);
                info!(
                    generation,
                    revision,
                    groups = casters.len(),
                    poses = draft.poses,
                    membership_wall_us = draft.started.elapsed().as_micros() as u64,
                    "complete authored C3 current placement membership"
                );
                early.ready = Some(Arc::new(casters));
            }
            return;
        }
    }
}

impl Page {
    fn verify(
        &mut self,
        member: CookedShadowMember<'_>,
        packet: &PreparedShadowPage,
        arena: &CasterArena,
        geometry: &MeshStream,
        meshes: &Query<Placements, Without<NotShadowCaster>>,
        room: Entity,
        layers: &RenderLayers,
        remaining: u64,
    ) {
        let Some((key, pose)) = packet.caster(member.ordinal) else {
            return;
        };
        let CasterGeometry::Mesh(slot) = key.geometry else {
            return;
        };
        let Ok((render, mesh, material, transform, parent, render_layers, instances)) =
            meshes.get(member.entity)
        else {
            return;
        };
        if !self.groups.contains_key(&member.entity) && self.groups.len() as u64 >= remaining {
            return;
        }
        let group = self.groups.entry(member.entity).or_insert_with(|| Group {
            render: render.id(),
            slot,
            members: member.num_members,
            confirmed: 0,
            material: member.material,
            valid: geometry
                .spatial_lods(slot)
                .handles()
                .into_iter()
                .flatten()
                .any(|id| id == mesh.id()),
        });
        let affine = crate::transform(pose).compute_affine();
        group.valid &= group.render == render.id()
            && group.slot == slot
            && group.members == member.num_members
            && group.material == material.id()
            && group.material == member.material
            && parent.parent() == room
            && render_layers == layers
            && member.record.marker.is_none()
            && arena.source.caster_key(&member.record.base) == Some(key)
            && pose == member.record.pose
            && affine.matrix3.determinant() > 0.
            && if let Some(instances) = instances {
                transform.affine() == bevy::math::Affine3A::IDENTITY
                    && instances.transforms().len() == group.members as usize
                    && instances.transforms().get(group.confirmed as usize) == Some(&affine)
            } else {
                group.members == 1 && group.confirmed == 0 && transform.affine() == affine
            };
        if group.valid {
            group.confirmed += 1;
        }
    }
}

fn choose(world: &mut World) {
    if !withdraw_static_shadow_depth(world) {
        return;
    }
    let outcome = world.resource_scope(|world, mut early: Mut<Early>| {
        world.resource_scope(|world, mut upload: Mut<Upload>| {
            prepare(world, &mut early, &mut upload)
        })
    });
    let result = match outcome {
        Ok((generation, camera, seed, mirror)) => {
            let linked = mirror.is_some();
            if offer_static_shadow_depth(world, generation, camera, seed, mirror) {
                Ok(linked)
            } else {
                Err("current physical shadow owner refused the atlas")
            }
        }
        Err(reason) => Err(reason),
    };
    let mut early = world.resource_mut::<Early>();
    if early.last_result != Some(result) {
        match result {
            Ok(mirror) => info!(
                mirror,
                "selected approximate complete authored C3 depth before queue"
            ),
            Err(reason) => info!(reason, "complete authored C3 retained stock before queue"),
        }
        early.last_result = Some(result);
    }
}

fn camera(world: &mut World, owner: Entity) -> Option<Entity> {
    let mut cameras = world.query_filtered::<(Entity, &ExtractedView), With<ExtractedCamera>>();
    let mut matching = cameras.iter(world).filter_map(|(entity, view)| {
        let retained = view.retained_view_entity;
        (retained.main_entity.id() == owner
            && retained.auxiliary_entity.is_none()
            && retained.subview_index == 0)
            .then_some(entity)
    });
    let camera = matching.next()?;
    matching.next().is_none().then_some(camera)
}

fn c3(
    world: &World,
    camera: Entity,
    sun: Entity,
    layers: &RenderLayers,
) -> Option<ShadowOverlayView> {
    let lights = world.get::<ViewLightEntities>(camera)?;
    let mut matching = lights.lights.iter().filter_map(|&entity| {
        let view = ShadowOverlayView::current(world, entity)?;
        (view.retained.main_entity.id() == sun
            && view.retained.subview_index == 3
            && world
                .get::<RenderLayers>(entity)
                .is_some_and(|live| live.intersects(layers)))
        .then_some(view)
    });
    let view = matching.next()?;
    matching.next().is_none().then_some(view)
}

type Offer = (
    StaticShadowDepthGeneration,
    Entity,
    StaticShadowSeed,
    Option<(Entity, StaticShadowSeed)>,
);

fn prepare(
    world: &mut World,
    early: &mut Early,
    upload: &mut Upload,
) -> Result<Offer, &'static str> {
    let (Some(owner), Some(sun), Some(scene), Some(rays), Some(arena), Some(producer)) = (
        upload.eye,
        upload.sun,
        upload.wanted.as_ref(),
        upload.projected_rays,
        upload.resident.as_ref(),
        upload.producer.as_mut(),
    ) else {
        return Err("whole authored atlas producer or scene is pending");
    };
    if upload.current_rays != Some(rays) {
        return Err("authored sun differs from the rasterized atlas");
    }
    if !producer.complete() {
        return Err("whole authored atlas has unpublished tiles");
    }
    let (revision, atlas) = producer.identity();
    if early.source != Some((revision, scene.room)) {
        return Err("current authored placement membership does not own the atlas");
    }
    let covered = early
        .ready
        .clone()
        .ok_or("current authored placements have not been certified")?;
    let camera = camera(world, owner).ok_or("current primary camera is unavailable")?;
    let primary =
        c3(world, camera, sun, &early.room_layers).ok_or("current primary C3 is unavailable")?;
    let mirror = world
        .get::<PlanarWaterReceiver>(camera)
        .map(|receiver| receiver.0)
        .and_then(|link| {
            let camera = self::camera(world, link.mirror)?;
            (world.get::<PlanarWaterCapture>(camera)?.0 == link).then_some(camera)
        })
        .and_then(|camera| Some((camera, c3(world, camera, sun, &early.room_layers)?)));
    let policy = early.policy;
    let bytes = 2 * (u64::from(policy.table_bytes.get()) + 80);
    if arena
        .body_bytes
        .saturating_add(producer.reserved_bytes())
        .saturating_add(bytes)
        > u64::from(upload.settings.gpu_bytes.get())
    {
        return Err("complete C3 resolve exceeds the arena byte ceiling");
    }
    let started = Instant::now();
    let budget = Duration::from_micros(u64::from(policy.prepare_budget_us.get()));
    let pipeline = early
        .pipeline
        .as_ref()
        .ok_or("complete C3 resolve pipeline is unavailable")?;
    let grid = arena
        .payloads
        .coverage()
        .grid()
        .ok_or("cooked light grid is unavailable")?;
    let bounds = scene.placements.space().bounds;
    let bounds = WorldBounds::new(bounds.min.map(f64::from), bounds.max.map(f64::from))
        .ok_or("cooked world bounds are invalid")?;
    let mut seed = |view: ShadowOverlayView, resolve: &mut Option<Resolve>| {
        if started.elapsed() >= budget {
            return None;
        }
        let clip = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits));
        let (footprint, inverse) = grid.stock_layer_footprint(clip, view.size, bounds)?;
        let tiles = NonZeroU32::new(u32::try_from(footprint.tiles().count()).ok()?)?;
        let (depth, table) = producer.receiver(
            &footprint,
            arena,
            upload.submission,
            policy.table_bytes.get() as usize,
        )?;
        let inputs = resolve
            .as_mut()?
            .bind(world, pipeline, atlas, &depth, table, inverse, view.size);
        (started.elapsed() < budget).then(|| StaticShadowSeed {
            view,
            covered: covered.clone(),
            pipeline: pipeline.clone(),
            inputs,
            tiles,
        })
    };
    let [primary_buffers, mirror_buffers] = &mut early.resolve;
    let main = seed(primary, primary_buffers)
        .ok_or("whole atlas did not cover the current primary C3 within budget")?;
    let mirror = mirror.and_then(|(camera, view)| Some((camera, seed(view, mirror_buffers)?)));
    let generation = StaticShadowDepthGeneration {
        revision: NonZeroU64::new(revision).ok_or("invalid atlas generation")?,
        atlas,
        rays,
    };
    Ok((generation, camera, main, mirror))
}

struct Resolve {
    table: Buffer,
    cascade: Buffer,
    previous_table: Option<ReceiverTable>,
    previous_cascade: [u8; 80],
    bind_group: Option<(bevy::render::render_resource::TextureId, BindGroup)>,
}

impl Resolve {
    fn new(device: &RenderDevice, bytes: u64) -> Self {
        let create = |size, usage| {
            device.create_buffer(&BufferDescriptor {
                label: Some("complete authored C3 resolve"),
                size,
                usage: usage | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        Self {
            table: create(bytes, BufferUsages::STORAGE),
            cascade: create(80, BufferUsages::UNIFORM),
            previous_table: None,
            previous_cascade: [0; 80],
            bind_group: None,
        }
    }

    fn bind(
        &mut self,
        world: &World,
        pipeline: &RenderPipeline,
        atlas: bevy::render::render_resource::TextureId,
        depth: &TextureView,
        table: ReceiverTable,
        inverse: Mat4,
        size: [u32; 2],
    ) -> BindGroup {
        let mut uniform = [0; 80];
        for (word, value) in uniform.chunks_exact_mut(4).zip(inverse.to_cols_array()) {
            word.copy_from_slice(&value.to_le_bytes());
        }
        uniform[64..68].copy_from_slice(&size[0].to_le_bytes());
        uniform[68..72].copy_from_slice(&size[1].to_le_bytes());
        let queue = world.resource::<RenderQueue>();
        if self.previous_cascade != uniform {
            queue.write_buffer(&self.cascade, 0, &uniform);
            self.previous_cascade = uniform;
        }
        if self
            .previous_table
            .as_ref()
            .is_none_or(|last| last.bytes() != table.bytes())
        {
            queue.write_buffer(&self.table, 0, table.bytes());
            self.previous_table = Some(table);
        }
        if let Some((current, group)) = &self.bind_group
            && *current == atlas
        {
            return group.clone();
        }
        let device = world.resource::<RenderDevice>();
        let layout = pipeline.get_bind_group_layout(0);
        let group: BindGroup = device
            .wgpu_device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("complete authored C3 resolve"),
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.cascade.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self.table.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(depth),
                    },
                ],
            })
            .into();
        self.bind_group = Some((atlas, group.clone()));
        group
    }
}

fn prepare_pipeline(device: Res<RenderDevice>, mut early: ResMut<Early>) {
    let bytes = u64::from(early.policy.table_bytes.get());
    let limits = device.limits();
    if bytes < ReceiverTable::disabled_storage().len() as u64
        || bytes % 16 != 0
        || bytes > u64::from(limits.max_storage_buffer_binding_size)
        || bytes > limits.max_buffer_size
    {
        return;
    }
    let raw = device.wgpu_device();
    let shader = raw.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("complete authored C3 resolve"),
        source: wgpu::ShaderSource::Wgsl(include_str!("tile_stock_resolve.wgsl").into()),
    });
    let pipeline = raw.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("complete authored C3 resolve"),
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
            entry_point: Some("fragment"),
            compilation_options: Default::default(),
            targets: &[],
        }),
        multiview_mask: None,
        cache: None,
    });
    early.pipeline = Some(pipeline.into());
    early.resolve = std::array::from_fn(|_| Some(Resolve::new(&device, bytes)));
}
