//! Complete fixed-sun authored depth, selected before stock C3 queueing.

use super::{
    super::{tile_coverage::WorldBounds, tile_payload::CasterAlpha, tile_receiver::ReceiverTable},
    Upload,
};
use crate::{
    config::CookedShadowReceiver,
    geometry::MeshStream,
    stream::{CertifiedPackedShadowDraw, PackedShadowProofBudget, Stream},
    texture::TextureStream,
};
use bevy::{
    app::SubApp,
    camera::visibility::{NoFrustumCulling, RenderLayers},
    ecs::world::EntityRef,
    pbr::{
        CoveredShadowCasters, PlanarWaterCapture, PlanarWaterReceiver, ShadowOverlayView,
        StaticShadowDepthGeneration, StaticShadowSeed, ViewLightEntities,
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
use mundus_world::{BaseAlpha, PlacementPageId};
use std::{
    mem::size_of,
    num::{NonZeroU32, NonZeroU64},
    sync::Arc,
    time::{Duration, Instant},
};

#[path = "tile_runtime_authority.rs"]
mod authority;

use authority::{Authority, ProofFailure, Writer, Writers};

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
            authority: Authority::default(),
            writers: Writers::default(),
            member_wait: None,
            last_result: None,
        })
        .add_systems(RenderStartup, prepare_pipeline)
        .add_systems(
            ExtractSchedule,
            (authority::check, collect).chain().after(super::extract),
        )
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
    authority: Authority,
    writers: Writers,
    member_wait: Option<&'static str>,
    last_result: Option<Result<bool, &'static str>>,
}

struct Draft {
    after: Option<PlacementPageId>,
    page: Option<Page>,
    casters: CoveredShadowCasters,
    writers: Writers,
    poses: u64,
    started: Instant,
}

struct Page {
    id: PlacementPageId,
    root: Entity,
    next: usize,
    count: usize,
}

fn collect(
    stream: Extract<Res<Stream>>,
    geometry: Extract<Res<MeshStream>>,
    entities: Extract<Query<EntityRef>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    textures: Extract<Option<Res<TextureStream>>>,
    certificate_budget: Extract<Res<PackedShadowProofBudget>>,
    upload: Res<Upload>,
    mut early: ResMut<Early>,
) {
    let inputs = (|| {
        let arena = upload.resident.as_ref()?;
        let scene = upload.wanted.as_ref()?;
        if !Arc::ptr_eq(arena.source.placements(), &scene.placements) {
            return None;
        }
        if !early.authority.current(&scene.placements, scene.room) {
            return None;
        }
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
            writers: Writers::default(),
            poses: 0,
            started: Instant::now(),
        });
    }
    let budget = Duration::from_micros(u64::from(early.policy.membership_budget_us.get()));
    // Account for the published lookup and its replacement independently.
    // Only the current physical draw registry is rebuilt after a view revision.
    let per_group =
        (3 * (size_of::<Writer>() + size_of::<MainEntity>() + 2 * size_of::<Entity>())) as u64;
    let old_registry = per_group.saturating_mul(early.writers.draws.len() as u64);
    let limit = u64::from(upload.settings.packet_bytes.get())
        .saturating_sub(arena.packet_bytes())
        .saturating_sub(certificate_budget.used_bytes())
        .saturating_sub(old_registry)
        / per_group;
    let start = Instant::now();
    let layers = early.room_layers.clone();
    if !entities
        .get(room)
        .is_ok_and(|root| authority::root_current(root, None))
    {
        early
            .authority
            .revoke("authored room root moved or was hidden");
        early.ready = None;
        early.draft = None;
        return;
    }
    let current_image = |slot| textures.as_ref()?.confirmed_tail(slot).map(|(id, _, _)| id);
    let image_may_be_pending = |slot, id| {
        textures.as_ref().is_none_or(|textures| {
            textures.confirmed_tail(slot).is_none()
                || textures.active_images(slot).contains(&Some(id))
        })
    };
    let Some(draft) = &mut early.draft else {
        return;
    };
    while start.elapsed() < budget {
        if let Some(page) = &mut draft.page {
            let Some(owner) = pages
                .ready_page(page.id)
                .filter(|owner| owner.root() == page.root)
            else {
                early.draft = None;
                early.member_wait = Some("published page no longer owns its current prepared draw");
                return;
            };
            if page.next == page.count {
                draft.page = None;
                continue;
            }
            let Some(draw) = owner.certified_draw(page.next) else {
                early.draft = None;
                early.member_wait =
                    Some("published page lacks a complete authored draw certificate");
                return;
            };
            if draft.casters.len() as u64 >= limit {
                early.draft = None;
                early.member_wait =
                    Some("current authored writer proof exceeds its packet allowance");
                return;
            }
            let main = draw.entity;
            let (writer, alpha, members) = match page.verify(
                draw,
                &geometry,
                &entities,
                &layers,
                &materials,
                current_image,
                image_may_be_pending,
            ) {
                Ok(accepted) => accepted,
                Err(ProofFailure::Pending(reason)) => {
                    let page_id = page.id;
                    let draw = page.next;
                    if early.member_wait != Some(reason) {
                        info!(
                            ?page_id,
                            draw,
                            ?main,
                            reason,
                            "published authored C3 writer awaiting current ownership"
                        );
                    }
                    early.member_wait = Some(reason);
                    return;
                }
                Err(ProofFailure::Changed(reason)) => {
                    let page_id = page.id;
                    let draw = page.next;
                    warn!(
                        ?page_id,
                        draw,
                        ?main,
                        reason,
                        "published authored C3 writer changed"
                    );
                    early.authority.revoke(reason);
                    early.ready = None;
                    early.draft = None;
                    return;
                }
            };
            if draft.casters.insert(main.into(), writer.render).is_some()
                || draft
                    .writers
                    .materials
                    .insert(writer.material, alpha)
                    .is_some_and(|old| old != alpha)
            {
                early
                    .authority
                    .revoke("a certified writer belongs to multiple packed groups");
                early.ready = None;
                early.draft = None;
                return;
            }
            draft.poses += u64::from(members);
            draft.writers.draws.insert(main, writer);
            page.next += 1;
        } else if let Some(id) = pages.next_page(draft.after) {
            let Some(page) = pages.ready_page(id) else {
                early.draft = None;
                early.member_wait =
                    Some("published packed page is waiting for current draw readiness");
                return;
            };
            let Some(count) = page.certified_draw_count() else {
                early.draft = None;
                early.member_wait = Some("packed page's authored draw certificate is unavailable");
                return;
            };
            let root = page.root();
            if !entities
                .get(root)
                .is_ok_and(|root| authority::root_current(root, Some(room)))
            {
                early
                    .authority
                    .revoke("authored page root moved or was hidden");
                early.ready = None;
                early.draft = None;
                return;
            }
            draft.after = Some(id);
            draft.writers.pages.insert(root, id);
            draft.page = Some(Page {
                id,
                root,
                next: 0,
                count,
            });
        } else {
            let draft = early
                .draft
                .take()
                .expect("complete authored C3 writer scan");
            if pages.revision() == revision && !draft.casters.is_empty() {
                info!(
                    generation,
                    revision,
                    groups = draft.casters.len(),
                    poses = draft.poses,
                    pages = draft.writers.pages.len(),
                    certificate_bytes = certificate_budget.used_bytes(),
                    membership_wall_us = draft.started.elapsed().as_micros() as u64,
                    "complete authored C3 current placement membership"
                );
                early.writers = draft.writers;
                early.member_wait = None;
                early.ready = Some(Arc::new(draft.casters));
            }
            return;
        }
    }
}

impl Page {
    fn verify(
        &self,
        draw: CertifiedPackedShadowDraw<'_>,
        geometry: &MeshStream,
        entities: &Query<EntityRef>,
        layers: &RenderLayers,
        materials: &Assets<StandardMaterial>,
        current_image: impl FnOnce(usize) -> Option<AssetId<Image>>,
        image_may_be_pending: impl FnOnce(usize, AssetId<Image>) -> bool,
    ) -> Result<(Writer, CasterAlpha, u32), ProofFailure> {
        use ProofFailure::{Changed, Pending};
        let recipe = draw.writer;
        let alpha = match recipe.alpha {
            BaseAlpha::Opaque {} => CasterAlpha::Opaque,
            BaseAlpha::Mask { cutoff } => CasterAlpha::Mask {
                cutoff: cutoff.to_bits(),
                texture: recipe.texture,
            },
            BaseAlpha::Blend { .. } => {
                return Err(Changed("published writer is a blended material"));
            }
        };
        let entity = entities
            .get(draw.entity)
            .map_err(|_| Changed("live published writer entity does not exist"))?;
        let render = entity
            .get::<RenderEntity>()
            .ok_or(Pending("writer render identity is pending"))?;
        authority::validate_material(
            alpha,
            materials.get(draw.material),
            current_image,
            image_may_be_pending,
        )?;
        // Stock removes this temporary flag when it publishes the ready page.
        if entity.contains::<NoFrustumCulling>() {
            return Err(Pending("writer is still leaving placement preparation"));
        }
        let writer = Writer {
            page: self.id,
            draw: self.next,
            parent: self.root,
            material: draw.material,
            slot: recipe.slot,
            render: render.id(),
            pose: recipe.pose,
            instances: recipe.instances.clone(),
            bounds: Some(recipe.bounds),
            no_cpu_culling: false,
            no_frustum_culling: false,
        };
        writer.validate(entity, layers, draw.mesh, |mesh| {
            authority::authored_mesh(geometry, recipe.slot, mesh)
        })?;
        Ok((writer, alpha, recipe.members))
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
    if !early.authority.current(&scene.placements, scene.room) {
        return Err("whole authored writer source is no longer current");
    }
    if !world
        .resource::<RenderDevice>()
        .features()
        .contains(wgpu::Features::DEPTH_CLIP_CONTROL)
    {
        return Err("complete source requires hardware directional unclipped depth");
    }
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
    if let Some(reason) = early.member_wait {
        return Err(reason);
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
