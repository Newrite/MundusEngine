//! Measure the real deferred commands and depth attachment on selected frames.
use super::*;
use bevy::render::{
    render_phase::{BinnedDrawLoopTiming, PrivateIndexedMultiDraw},
    renderer::RenderAdapter,
};
use std::io::Write;

#[derive(Default)]
struct Ready {
    draws: [AtomicU64; 2],
    triangles: [AtomicU64; 2],
}
struct Observe {
    eye: Entity,
    ready: Arc<Ready>,
    inner: Box<dyn StaticIndexedDrawSource>,
}
impl StaticIndexedDrawSource for Observe {
    fn bulk_ready(&self, view: Entity) -> bool {
        self.inner.bulk_ready(view)
    }
    fn arguments(&self, draw: StaticIndexedDraw) -> Option<(&Buffer, u64)> {
        self.observe(&draw);
        self.inner.arguments(draw)
    }
    fn try_bulk_arguments(&self, draw: &StaticIndexedDraw) -> Option<(&Buffer, u64)> {
        let args = self.inner.try_bulk_arguments(draw)?;
        self.observe(draw);
        Some(args)
    }
}

#[cfg(test)]
#[test]
fn a_different_tuple_installed_under_the_same_deferred_draw_id_uses_stock() {
    use bevy::render::render_phase::PrivateUnbatchableBinDraw;
    let mut world = World::new();
    macro_rules! initialize_phase {
        ($phase:ty) => {{
            let original =
                RenderCommandState::<$phase, DrawPrepass<DrawMaterialMesh>>::new(&mut world);
            world.init_resource::<DrawFunctions<$phase>>();
            world
                .resource::<DrawFunctions<$phase>>()
                .write()
                .add_with::<DrawPrepass, _>(original);
        }};
    }
    initialize_phase!(Opaque3dDeferred);
    initialize_phase!(AlphaMask3dDeferred);
    bevy::pbr::install_deferred_static_bins(&mut world);
    let alternate = RenderCommandState::<Opaque3dDeferred, DrawPrepass>::new(&mut world);
    let hook = world.resource::<PrivateUnbatchableBinDraw<Opaque3dDeferred>>();
    let mut registry = world.resource::<DrawFunctions<Opaque3dDeferred>>().write();
    assert!(hook.accepts(registry.get_mut(hook.stock).unwrap()));
    registry.draw_functions[hook.stock.0 as usize] = Box::new(alternate);
    assert!(!hook.accepts(registry.get_mut(hook.stock).unwrap()));
}

#[cfg(test)]
#[test]
fn a_declined_bulk_item_is_observed_once_by_the_stock_fallback() {
    use bevy::render::render_resource::BufferId;
    let eye = World::new().spawn_empty().id();
    let observer = Observe {
        eye,
        ready: Arc::new(Ready::default()),
        inner: Box::new(Empty),
    };
    let draw = StaticIndexedDraw {
        view: eye,
        entity: eye.into(),
        phase: TypeId::of::<AlphaMask3dDeferred>(),
        mesh: AssetId::default(),
        pipeline: CachedRenderPipelineId::new(2),
        index_buffer: BufferId::new(),
        index_end: 12,
        first_index: 3,
        index_count: 9,
        instances: 5..7,
        slot: None,
    };
    assert!(!observer.bulk_ready(eye));
    assert!(observer.try_bulk_arguments(&draw).is_none());
    assert_eq!(observer.ready.draws[1].load(Relaxed), 0);
    assert!(observer.arguments(draw).is_none());
    assert_eq!(observer.ready.draws[1].load(Relaxed), 1);
    assert_eq!(observer.ready.triangles[1].load(Relaxed), 6);
}
impl Observe {
    fn observe(&self, draw: &StaticIndexedDraw) {
        if draw.view == self.eye
            && let Some(i) = phase_index(draw.phase).and_then(|i| i.checked_sub(4))
        {
            self.ready.draws[i].fetch_add(1, Relaxed);
            self.ready.triangles[i].fetch_add(
                u64::from(draw.index_count / 3)
                    * u64::from(draw.instances.end - draw.instances.start),
                Relaxed,
            );
        }
    }
}
#[derive(Resource, Default)]
struct Sample(Option<Arc<Ready>>);
pub(super) fn install(render: &mut bevy::app::SubApp, native_mdi: bool) {
    if native_mdi {
        render.add_systems(RenderStartup, configure_mdi);
    }
    render
        .init_resource::<Sample>()
        .insert_resource(BinnedDrawLoopTiming {
            view: Entity::PLACEHOLDER,
            phases: [
                TypeId::of::<Opaque3dDeferred>(),
                TypeId::of::<AlphaMask3dDeferred>(),
            ],
            elapsed_ns: default(),
            indexed_runs: default(),
        })
        .add_systems(ExtractSchedule, reset_observation)
        .add_systems(
            Core3d,
            arm.in_set(Core3dSystems::Prepass)
                .after(staged::early)
                .before(early_prepass),
        )
        .add_systems(
            Core3d,
            finish
                .after(Core3dSystems::Prepass)
                .before(Core3dSystems::MainPass),
        );
}

fn configure_mdi(mut commands: Commands, adapter: Res<RenderAdapter>) {
    let max_count = native_mdi_limit(&adapter);
    info!("mixed deferred private indexed MDI native_max_count={max_count}");
    if max_count > 1 {
        commands.insert_resource(PrivateIndexedMultiDraw {
            view: Entity::PLACEHOLDER,
            phases: [
                TypeId::of::<Opaque3dDeferred>(),
                TypeId::of::<AlphaMask3dDeferred>(),
            ],
            max_count,
        });
    }
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "android"))]
fn native_mdi_limit(adapter: &RenderAdapter) -> u32 {
    // SAFETY: read the guard's cached adapter capabilities only. No raw handles
    // escape the borrow or are passed back to the device.
    let Some(vulkan) = (unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }) else {
        return 0;
    };
    // wgpu-hal enables multiDrawIndirect whenever supported. Its Vulkan command
    // encoder emits one vkCmdDrawIndexedIndirect up to this same physical limit.
    if vulkan
        .get_physical_device_features()
        .get_core()
        .multi_draw_indirect
        == 0
    {
        return 0;
    }
    vulkan
        .physical_device_capabilities()
        .properties()
        .limits
        .max_draw_indirect_count
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "android")))]
fn native_mdi_limit(_: &RenderAdapter) -> u32 {
    0
}
type MixedEye = (
    With<DeferredPrepass>,
    With<DepthPrepass>,
    With<NoIndirectDrawing>,
);
// A released or portal-owned camera may never run arm/finish on the next frame.
fn reset_observation(
    mut sample: ResMut<Sample>,
    mut loops: ResMut<BinnedDrawLoopTiming>,
    native: Option<ResMut<PrivateIndexedMultiDraw>>,
) {
    sample.0 = None;
    loops.view = Entity::PLACEHOLDER;
    if let Some(mut scope) = native {
        scope.view = Entity::PLACEHOLDER;
    }
}

#[cfg(test)]
#[test]
fn new_extraction_disarms_a_missing_or_portal_owned_eye() {
    use bevy::ecs::system::RunSystemOnce;
    let mut world = World::new();
    let old_eye = world.spawn_empty().id();
    world.insert_resource(PrivateIndexedMultiDraw {
        view: old_eye,
        phases: [
            TypeId::of::<Opaque3dDeferred>(),
            TypeId::of::<AlphaMask3dDeferred>(),
        ],
        max_count: 15,
    });
    world.insert_resource(Sample(Some(Arc::new(Ready::default()))));
    world.insert_resource(BinnedDrawLoopTiming {
        view: old_eye,
        phases: [
            TypeId::of::<Opaque3dDeferred>(),
            TypeId::of::<AlphaMask3dDeferred>(),
        ],
        elapsed_ns: default(),
        indexed_runs: default(),
    });
    world.run_system_once(reset_observation).unwrap();
    assert!(world.resource::<Sample>().0.is_none());
    assert_eq!(
        world.resource::<PrivateIndexedMultiDraw>().view,
        Entity::PLACEHOLDER
    );
    assert_eq!(
        world.resource::<BinnedDrawLoopTiming>().view,
        Entity::PLACEHOLDER
    );
}

fn arm(
    view: ViewQuery<&ExtractedView, MixedEye>,
    state: Res<Extracted>,
    mut sample: ResMut<Sample>,
    mut loops: ResMut<BinnedDrawLoopTiming>,
    mut draws: ResMut<StaticIndexedDraws>,
    native: Option<ResMut<PrivateIndexedMultiDraw>>,
) {
    let eye = view.entity();
    if Some(view.into_inner().retained_view_entity) != state.eye {
        return;
    }
    if let Some(mut scope) = native {
        scope.view = eye;
    }
    if !state.sample {
        return;
    }
    let ready = Arc::new(Ready::default());
    if let Some(issue) = state.issue.clone() {
        draws.observe_issue = Some(Box::new(
            move |view, phase, mesh, indices, instances, args| {
                if view == eye
                    && phase == TypeId::of::<AlphaMask3dDeferred>()
                    && issue.mesh == Some(mesh)
                {
                    issue.record(indices, instances, args);
                }
            },
        ));
    }
    loops.view = eye;
    loops.elapsed_ns = default();
    loops.indexed_runs = default();
    let inner = std::mem::replace(&mut draws.source, Box::new(Empty));
    draws.source = Box::new(Observe {
        eye,
        inner,
        ready: ready.clone(),
    });
    sample.0 = Some(ready);
}
fn finish(
    view: ViewQuery<ViewData, MixedEye>,
    state: Res<Extracted>,
    sample: Res<Sample>,
    loops: Res<BinnedDrawLoopTiming>,
    issue_target: Option<Res<issue::Target>>,
    mut ctx: RenderContext,
) {
    let eye = view.entity();
    let (v, _, depth, jitter, _) = view.into_inner();
    if !state.sample || loops.view != eye || Some(v.retained_view_entity) != state.eye {
        return;
    }
    let Some(ready) = &sample.0 else {
        return;
    };
    if let (Some(issue), Some(target)) = (&state.issue, issue_target.as_deref()) {
        issue.report(state.frame, state.row, eye, target);
    }
    info!(
        "deferred ready inputs mesh_frame={} flight_row={} draws={:?} triangles_before_indirect={:?} unbatchable_encode_ns={:?}",
        state.frame,
        state.row,
        ready.draws.each_ref().map(|x| x.load(Relaxed)),
        ready.triangles.each_ref().map(|x| x.load(Relaxed)),
        loops.elapsed_ns.each_ref().map(|x| x.load(Relaxed))
    );
    for (phase, runs) in ["deferred_opaque", "deferred_alpha_mask"]
        .into_iter()
        .zip(&loops.indexed_runs)
    {
        let summary = runs.lock().unwrap();
        info!(
            "deferred private indexed runs mesh_frame={} flight_row={} eye={eye:?} phase={phase} {summary:?}",
            state.frame, state.row,
        );
    }
    let Some(path) = state.depth_capture.clone() else {
        return;
    };
    let texture = depth.texture();
    if !depth.attachment.has_current_depth()
        || texture.sample_count() != 1
        || texture.format() != wgpu::TextureFormat::Depth32Float
        || !texture.usage().contains(wgpu::TextureUsages::COPY_SRC)
    {
        warn!("current deferred depth cannot be copied");
        return;
    }
    let size = texture.size();
    let width = size.width * 4;
    let pitch = width.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buf = ctx.render_device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("fixed deferred depth receipt"),
        size: u64::from(pitch) * u64::from(size.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let enc = ctx.command_encoder();
    let mut src = texture.as_image_copy();
    src.aspect = wgpu::TextureAspect::DepthOnly;
    enc.copy_texture_to_buffer(
        src,
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pitch),
                rows_per_image: Some(size.height),
            },
        },
        size,
    );
    let result = buf.clone();
    let frame = state.frame;
    let mut clip = v.clip_from_view;
    if let Some(j) = jitter {
        j.jitter_projection(&mut clip, Vec2::new(size.width as f32, size.height as f32));
    }
    let matrix = (clip * v.world_from_view.to_matrix().inverse()).to_cols_array();
    let offset = jitter.map(|j| j.offset);
    enc.map_buffer_on_submit(&buf,wgpu::MapMode::Read,..,move |status|{
        if status.is_ok() && let Ok(data)=result.slice(..).get_mapped_range(){
            let written=std::fs::File::create(&path).and_then(|f|{
                let mut output=std::io::BufWriter::new(f);
                for row in data.chunks_exact(pitch as usize) {output.write_all(&row[..width as usize])?;}
                output.flush()
            });
            match written {Ok(())=>info!("fixed deferred depth mesh_frame={frame} width={} height={} jitter={offset:?} clip_from_world={matrix:?} path={}",size.width,size.height,path.display()),Err(e)=>error!("fixed deferred depth write failed: {e}")}
            drop(data);result.unmap();
        }
    });
}
